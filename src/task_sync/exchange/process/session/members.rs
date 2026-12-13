//! Complete member observations. Linux requires a terminal leader and the
//! kernel's confirmation that no sibling threads remain. macOS sysctl supplies
//! the group including its zombies; raw bytes are checked before reading fields.

use std::io;

#[cfg(any(target_os = "macos", test))]
mod darwin;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Member {
    pub(super) pid: u32,
    pub(super) identity: u64,
    pub(super) terminal: bool,
}

#[cfg(target_os = "linux")]
pub(super) fn snapshot(group: u32) -> io::Result<Vec<Member>> {
    use std::{fs, io::Read};
    const MAX_PROCESSES: usize = 1_048_576;
    let mut members = Vec::new();
    for (count, entry) in fs::read_dir("/proc")?.enumerate() {
        if count >= MAX_PROCESSES {
            return Err(io::Error::other("process enumeration limit"));
        }
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        // The kernel can establish that a PID is unrelated without reading
        // its stat file. Only records for this group can affect its proof.
        if outside_group(pid, group)? {
            continue;
        }

        let read = |path: &std::path::Path| -> io::Result<Option<Stat>> {
            let mut bytes = Vec::new();
            let result =
                fs::File::open(path).and_then(|file| file.take(8193).read_to_end(&mut bytes));
            match result {
                // A process can disappear after open, while procfs fills stat.
                Err(error) if vanished(&error) => return Ok(None),
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            if bytes.len() > 8192 {
                return Err(io::Error::other("process stat limit"));
            }
            parse_stat(&bytes).map(Some)
        };
        let stat = match read(&entry.path().join("stat")) {
            Ok(Some(stat)) => stat,
            Ok(None) => {
                if outside_group(pid, group)? {
                    continue;
                }
                return Err(io::Error::other("owned process stat unavailable"));
            }
            Err(error) => {
                // It may have exited or changed groups during the read.
                if outside_group(pid, group)? {
                    continue;
                }
                return Err(error);
            }
        };
        if stat.group != group {
            continue;
        }
        if stat.pid != pid {
            return Err(io::Error::other("process identity mismatch"));
        }
        members.push(Member {
            pid,
            identity: stat.start,
            terminal: stat.terminal,
        });
    }
    members.sort_unstable();
    Ok(members)
}

#[cfg(target_os = "linux")]
fn outside_group(pid: u32, owned_group: u32) -> io::Result<bool> {
    use nix::{
        errno::Errno,
        unistd::{Pid, getpgid},
    };
    let pid =
        i32::try_from(pid).map_err(|_| io::Error::other("invalid procfs process identity"))?;
    if pid == 0 {
        return Err(io::Error::other("invalid procfs process identity"));
    }
    // A successful lookup can return 0 for a kernel thread. This still
    // proves it lies outside the owned, positive process group.
    match getpgid(Some(Pid::from_raw(pid))) {
        Ok(group) => Ok(group.as_raw().cast_unsigned() != owned_group),
        Err(Errno::ESRCH) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "linux")]
fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error())
}

#[cfg(any(target_os = "linux", test))]
struct Stat {
    pid: u32,
    group: u32,
    start: u64,
    terminal: bool,
}

#[cfg(any(target_os = "linux", test))]
fn parse_stat(bytes: &[u8]) -> io::Result<Stat> {
    let invalid = || io::Error::other("invalid process stat");
    // comm is allowed to contain spaces, newlines and parentheses.
    let open = bytes.iter().position(|b| *b == b'(').ok_or_else(invalid)?;
    let close = bytes.iter().rposition(|b| *b == b')').ok_or_else(invalid)?;
    let pid = std::str::from_utf8(bytes.get(..open).ok_or_else(invalid)?)
        .map_err(|_| invalid())?
        .trim()
        .parse()
        .map_err(|_| invalid())?;
    let rest =
        std::str::from_utf8(bytes.get(close + 1..).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let fields: Vec<_> = rest.split_ascii_whitespace().collect();
    let state = *fields.first().ok_or_else(invalid)?;
    if !matches!(
        state,
        "R" | "S" | "D" | "Z" | "X" | "x" | "T" | "t" | "W" | "I" | "P" | "K"
    ) {
        return Err(invalid());
    }
    // /proc/<pid>/task may be unavailable after the main thread exits while
    // siblings still live. Stat field 20 is the kernel's thread-group count.
    // A zero count supplies no proof, and a count above one means we must wait
    // for the siblings to leave the group before accepting a terminal leader.
    let threads = fields
        .get(17)
        .ok_or_else(invalid)?
        .parse::<u32>()
        .map_err(|_| invalid())?;
    Ok(Stat {
        pid,
        group: fields
            .get(2)
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?,
        start: fields
            .get(19)
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?,
        terminal: matches!(state, "Z" | "X" | "x") && threads == 1,
    })
}

#[cfg(target_os = "macos")]
pub(super) fn snapshot(group: u32) -> io::Result<Vec<Member>> {
    let bytes = macos_process_snapshot::process_group(group)?;
    darwin::decode(&bytes, group)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn snapshot(_: u32) -> io::Result<Vec<Member>> {
    Err(io::Error::other(
        "process membership unsupported on this Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stat_comm_does_not_shift_identity_or_terminal_fields() {
        let mut fields = vec!["0"; 20];
        fields[0] = "Z";
        fields[1] = "1";
        fields[2] = "73";
        fields[17] = "1";
        fields[19] = "987";
        let tail = fields.join(" ");
        let stat = parse_stat(format!("42 (a ) spaced\n(name) {tail}").as_bytes()).unwrap();
        assert_eq!(
            (stat.pid, stat.group, stat.start, stat.terminal),
            (42, 73, 987, true)
        );
        for thread_count in ["0", "2"] {
            fields[17] = thread_count;
            assert!(
                !parse_stat(format!("42 (terminated leader) {}", fields.join(" ")).as_bytes())
                    .unwrap()
                    .terminal
            );
        }
        assert!(parse_stat(b"42 (bad) Z 1").is_err());
    }
}

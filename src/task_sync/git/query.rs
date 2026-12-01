//! Shared bounded local Git execution; callers supply fixed argument vectors.

use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, ChildStdout, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 1024 * 1024;

/// The output limit of a listing that names folder paths: two records for
/// each of the 100,000 tasks a folder may hold, such as a diff's old and new
/// side or a status that lists a deleted file beside an untracked one, of at
/// most 512 bytes each, plus 1 MiB for everything else.
pub(crate) const MAX_LISTING_BYTES: u64 = 2 * 100_000 * 512 + 1024 * 1024;

#[cfg(all(test, windows))]
pub(crate) mod test_clock;

#[cfg(test)]
type QueryHook = Box<dyn Fn(&str)>;
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_QUERY: std::cell::RefCell<Option<QueryHook>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum StderrPolicy {
    ErrorOnly,
    RequireEmpty,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("local Git admission query refused: {command} (exit {code:?})")]
    Nonzero { command: String, code: Option<i32> },
    #[error("Git admission output exceeded byte bound")]
    OutputLimit,
    #[error("local Git query exceeded its deadline")]
    Deadline,
    #[error("local Git query {command} reported unreadable input: {message}")]
    Stderr { command: String, message: String },
}

fn query_name<'a>(mut args: &[&'a str]) -> Result<&'a str> {
    while args.first() == Some(&"-c") {
        args = args
            .get(2..)
            .context("missing Git configuration override value")?;
    }
    args.first()
        .copied()
        .context("missing local Git query command")
}

pub(crate) fn run(
    root: &Path,
    args: &[&str],
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_observed(root, args, missing, input, bound)
}

// A multi-query read holds its own warning for the entire operation. Its
// component queries keep the same process bounds without new warning attempts.
pub(crate) fn run_observed(
    root: &Path,
    args: &[&str],
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
) -> Result<Vec<u8>> {
    ensure!(
        !bound.is_zero() && bound <= crate::source::MAX_BUDGET,
        "invalid local Git query deadline"
    );
    ensure!(
        input.is_none_or(|bytes| bytes.len() as u64 <= MAX_BYTES),
        "Git admission input exceeded byte bound"
    );
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    if args.first() == Some(&"check-ignore") {
        // check-ignore accepts pathname input, not pathspec magic. These inputs
        // are generated canonical project/task paths, never caller patterns.
        for name in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            command.env_remove(name);
        }
    }
    run_command_bounded(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        bound,
        StderrPolicy::ErrorOnly,
        MAX_BYTES,
    )
}

/// The NUL-terminated paths of `input` that an ignore rule effectively
/// excludes, as plain `check-ignore` reports them: a path a negated `!` rule
/// re-includes is not reported. Input and output take the folder listing
/// limit, so a whole folder's files are asked in one query.
pub(crate) fn ignored_paths(root: &Path, input: &[u8], bound: Duration) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    let mut command = super::command(root, &["check-ignore", "-z", "--stdin"]);
    command.env_remove("GIT_ATTR_SOURCE");
    // check-ignore accepts pathname input, not pathspec magic.
    for name in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    run_command_bounded(
        command,
        "check-ignore",
        true,
        Some((input, MAX_LISTING_BYTES)),
        bound,
        StderrPolicy::ErrorOnly,
        MAX_LISTING_BYTES,
    )
}

/// A path listing whose output grows with the number of paths it names, such
/// as a commit diff, under the caller's output limit instead of the general
/// one; every other bound and the hardened environment are the same.
pub(crate) fn run_listing_observed(
    root: &Path,
    args: &[&str],
    bound: Duration,
    output_limit: u64,
) -> Result<Vec<u8>> {
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    run_command_bounded(
        command,
        command_name,
        false,
        None,
        bound,
        StderrPolicy::ErrorOnly,
        output_limit,
    )
}

/// Run an already isolated local query with the same output and time bounds.
/// The caller owns its Git configuration and fixed argument vector.
pub(crate) fn run_command(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
    stderr_policy: StderrPolicy,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_command_bounded(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        bound,
        stderr_policy,
        MAX_BYTES,
    )
}

/// Exact raw evidence blob under its reader's already observed operation.
pub(super) fn evidence_blob_observed(
    root: &Path,
    oid: &str,
    bound: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    crate::task_sync::ledger::oid(oid)?;
    ensure!(
        limit > 0 && limit <= crate::task_sync::evidence::limits::MAX_PACK_BYTES,
        "invalid evidence Git blob bound"
    );
    let command = super::command(root, &["cat-file", "blob", oid]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        None,
        bound,
        StderrPolicy::RequireEmpty,
        u64::try_from(limit)?,
    )
}

/// Many blobs through one `cat-file --batch` process under one deadline: one
/// object id per input line, each answered by its header, bytes and newline.
/// With `sizes_only`, `--batch-check` answers each with its header alone.
pub(super) fn batch_blobs_observed(
    root: &Path,
    input: &[u8],
    bound: Duration,
    output_limit: u64,
    stderr_policy: StderrPolicy,
    sizes_only: bool,
) -> Result<Vec<u8>> {
    let mode = if sizes_only {
        "--batch-check"
    } else {
        "--batch"
    };
    let command = super::command(root, &["cat-file", mode]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        Some((input, MAX_BYTES)),
        bound,
        stderr_policy,
        output_limit,
    )
}

/// Resolve exact commit paths to object metadata in one query, without
/// opening blob bodies.
pub(super) fn batch_path_metadata(
    root: &Path,
    input: &[u8],
    bound: Duration,
    output_limit: u64,
) -> Result<Vec<u8>> {
    let command = super::command(root, &["cat-file", "--batch-check"]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        Some((input, MAX_LISTING_BYTES)),
        bound,
        StderrPolicy::RequireEmpty,
        output_limit.min(MAX_LISTING_BYTES),
    )
}

fn run_command_bounded(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    bound: Duration,
    stderr_policy: StderrPolicy,
    output_limit: u64,
) -> Result<Vec<u8>> {
    run_command_read_stdout(
        command,
        command_name,
        missing,
        input,
        bound,
        stderr_policy,
        move |stdout| {
            let mut bytes = Vec::new();
            stdout.take(output_limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > output_limit {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

/// Drain a Git byte stream directly into the caller's bounded-memory consumer.
/// Process lifetime and stderr retention have the same limits as buffered reads.
pub(crate) fn stream_command<T: Send + 'static>(
    command: std::process::Command,
    command_name: &str,
    bound: Duration,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<T> + Send + 'static,
) -> Result<T> {
    run_command_read_stdout(
        command,
        command_name,
        false,
        None,
        bound,
        stderr_policy,
        |stdout| read(stdout).map(|value| (value, false)),
    )
}

fn run_command_read_stdout<T: Send + 'static>(
    mut command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    bound: Duration,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<(T, bool)> + Send + 'static,
) -> Result<T> {
    ensure!(
        !bound.is_zero() && bound <= crate::source::MAX_BUDGET,
        "invalid local Git query deadline"
    );
    ensure!(
        input.is_none_or(|(bytes, limit)| bytes.len() as u64 <= limit),
        "Git admission input exceeded byte bound"
    );
    let start = Instant::now();
    #[cfg(all(test, windows))]
    let (start, pending_poll) = test_clock::begin(command_name, start);
    command.stdout(Stdio::piped());
    // The hardened command starts with stderr disabled. Both policies need
    // the bounded pipe: ErrorOnly preserves a failed command's diagnostic,
    // while RequireEmpty also refuses diagnostics from successful commands.
    command.stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    #[cfg(test)]
    BEFORE_QUERY.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(command_name);
        }
    });
    let mut child = command.spawn().context("start local Git admission query")?;
    let mut stderr_result = child.stderr.take().map(|stderr| {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stderr
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = sender.send(result);
        });
        receiver
    });
    let input_result = if let Some((input, _)) = input {
        let input = input.to_vec();
        let mut stdin = child.stdin.take().context("missing Git stdin")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        // A stalled stdin write must not bypass the existing child deadline.
        std::thread::spawn(move || {
            let _ = sender.send(stdin.write_all(&input));
        });
        Some(receiver)
    } else {
        None
    };
    let stdout = child.stdout.take().context("missing Git stdout")?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read(stdout));
    });
    // When a test clock injects a pending poll, exercise wait_for_exit first so
    // the controlled deadline check fires before draining stdout. Otherwise wait
    // on stdout EOF first (instant wakeup when Git closes stdout and exits) so
    // short queries never stall on a 10-15ms try_wait sleep.
    #[cfg(all(test, windows))]
    let wait_first = pending_poll;
    #[cfg(not(all(test, windows)))]
    let wait_first = false;
    let (status, (output, empty)) = if wait_first {
        let status = wait_for_exit(
            &mut child,
            start,
            bound,
            #[cfg(all(test, windows))]
            pending_poll,
        )?;
        let out = match receiver.recv_timeout(bound.saturating_sub(start.elapsed())) {
            Ok(result) => result?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Err(Failure::Deadline.into()),
            Err(error) => return Err(error).context("Git stdout read did not complete"),
        };
        (status, out)
    } else {
        let out = match receiver.recv_timeout(bound.saturating_sub(start.elapsed())) {
            Ok(result) => match result {
                Ok(out) => out,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::Deadline.into());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("Git stdout read did not complete");
            }
        };
        let status = wait_for_exit(
            &mut child,
            start,
            bound,
            #[cfg(all(test, windows))]
            pending_poll,
        )?;
        (status, out)
    };
    if let Some(receiver) = input_result {
        receiver.recv_timeout(bound.saturating_sub(start.elapsed()))??;
    }
    let strict_stderr = if stderr_policy == StderrPolicy::RequireEmpty {
        let receiver = stderr_result
            .take()
            .ok_or_else(|| stderr_failure(command_name, b"stderr capture is missing"))?;
        Some(receive_stderr(
            &receiver,
            command_name,
            bound.saturating_sub(start.elapsed()),
        )?)
    } else {
        None
    };
    if !(status.success() || (missing && status.code() == Some(1) && empty)) {
        let error = anyhow::Error::from(Failure::Nonzero {
            command: command_name.into(),
            code: status.code(),
        });
        if let Some(bytes) = strict_stderr {
            if !bytes.is_empty() {
                return Err(error.context(stderr_failure(command_name, &bytes)));
            }
        } else if let Some(receiver) = stderr_result {
            let bytes = receiver.recv_timeout(bound.saturating_sub(start.elapsed()))??;
            ensure!(
                bytes.len() as u64 <= MAX_BYTES,
                "Git admission error output exceeded byte bound"
            );
            if !bytes.is_empty() {
                return Err(error.context(error_context(command_name, &bytes)));
            }
        }
        return Err(error);
    }
    if let Some(stderr) = strict_stderr
        && !stderr.is_empty()
    {
        return Err(stderr_failure(command_name, &stderr).into());
    }
    if start.elapsed() >= bound {
        return Err(Failure::Deadline.into());
    }
    Ok(output)
}

fn stderr_failure(command: &str, bytes: &[u8]) -> Failure {
    let text = String::from_utf8_lossy(bytes);
    let mut message = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("Git wrote diagnostic output")
        .to_owned();
    let mut end = message.len().min(1024);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message.truncate(end);
    Failure::Stderr {
        command: command.to_owned(),
        message,
    }
}

// Worktree creation writes progress before its actual fatal diagnostic. Keep
// bounded multiline context, including the tail, without replacing Nonzero's
// typed cause or treating successful progress output as a failed admission.
fn error_context(command: &str, bytes: &[u8]) -> String {
    const LIMIT: usize = 4096;
    const MARKER: &str = "\n[diagnostic truncated]\n";
    let text = String::from_utf8_lossy(bytes);
    let message = if text.len() <= LIMIT {
        text.into_owned()
    } else {
        let mut head = 1024;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = text.len() - (LIMIT - head - MARKER.len());
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        format!("{}{}{}", &text[..head], MARKER, &text[tail..])
    };
    format!("local Git query {command} failed: {message}")
}

fn receive_stderr(
    receiver: &std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    command: &str,
    remaining: Duration,
) -> Result<Vec<u8>> {
    use std::sync::mpsc::RecvTimeoutError;
    let bytes = match receiver.recv_timeout(remaining) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            return Err(
                stderr_failure(command, format!("stderr read failed: {error}").as_bytes()).into(),
            );
        }
        Err(RecvTimeoutError::Timeout) => return Err(Failure::Deadline.into()),
        Err(RecvTimeoutError::Disconnected) => {
            return Err(stderr_failure(command, b"stderr read did not complete").into());
        }
    };
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Failure::OutputLimit.into());
    }
    Ok(bytes)
}

fn wait_for_exit(
    child: &mut Child,
    start: Instant,
    bound: Duration,
    #[cfg(all(test, windows))] mut pending_poll: bool,
) -> Result<ExitStatus> {
    let mut polls = 0u32;
    let result = wait_until_exit(
        || {
            #[cfg(all(test, windows))]
            if std::mem::take(&mut pending_poll) {
                return Ok(None);
            }
            child.try_wait()
        },
        || bound.saturating_sub(start.elapsed()),
        || {
            polls = polls.saturating_add(1);
            match polls {
                1..=4 => std::thread::yield_now(),
                5..=8 => std::thread::sleep(Duration::from_millis(1)),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        },
    );
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(crate) fn wait_until_exit<T>(
    mut poll: impl FnMut() -> std::io::Result<Option<T>>,
    mut remaining: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
) -> Result<T> {
    loop {
        match poll() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if !remaining().is_zero() => pause(),
            Ok(None) => return Err(Failure::Deadline.into()),
            Err(error) => return Err(error).context("local Git query failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_stderr_is_not_usable_input() {
        const ENV: &str = "ENGRAM_GIT_QUERY_STDERR_TEST";
        if let Ok(mode) = std::env::var(ENV) {
            if mode == "stderr" {
                eprintln!("error: child path: Filename too long");
            } else if mode == "long" {
                eprintln!("{}\nsecond line", "🙂".repeat(1024));
            } else if mode == "failure" {
                eprintln!("Preparing worktree (new branch 'engram-data')");
                eprintln!("{}", "🙂".repeat(2048));
                eprintln!("fatal: cannot create data worktree: diagnostic fixture");
                std::process::exit(7);
            }
            return;
        }
        let child = |mode| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact",
                "task_sync::git::query::tests::successful_stderr_is_not_usable_input",
                "--nocapture",
            ]);
            command.env(ENV, mode).stderr(Stdio::piped());
            command
        };
        let run = |mode, policy| {
            run_command(
                child(mode),
                "status",
                false,
                None,
                Duration::from_secs(5),
                policy,
            )
        };
        assert!(run("stderr", StderrPolicy::ErrorOnly).is_ok());
        let error = run("stderr", StderrPolicy::RequireEmpty).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Stderr { .. })
        ));
        assert!(error.to_string().contains("Filename too long"));
        assert!(run("empty", StderrPolicy::RequireEmpty).is_ok());
        let error = run("long", StderrPolicy::RequireEmpty).unwrap_err();
        let Some(Failure::Stderr { message, .. }) = error.downcast_ref::<Failure>() else {
            panic!("expected a named stderr refusal: {error}");
        };
        assert_eq!(message.len(), 1024);
        assert!(!message.contains("second line"));
        // Exercise the hardened constructor's disabled stderr, rather than
        // relying on a caller that already happened to request a pipe.
        let mut command = child("failure");
        command.stderr(Stdio::null());
        let error = run_command(
            command,
            "worktree",
            false,
            None,
            Duration::from_secs(5),
            StderrPolicy::ErrorOnly,
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Nonzero { code: Some(7), .. })
        ));
        assert!(format!("{error:#}").contains("diagnostic fixture"));
        assert!(error.to_string().contains("Preparing worktree"));
        assert!(error.to_string().contains("[diagnostic truncated]"));
        assert!(error.to_string().len() <= 4096 + "local Git query worktree failed: ".len());
    }

    #[test]
    fn stderr_requires_complete_bounded_delivery() {
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(sender);
        let error = receive_stderr(&receiver, "status", Duration::from_secs(1)).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Stderr { .. })
        ));

        let (_sender, receiver) = std::sync::mpsc::channel();
        let error = receive_stderr(&receiver, "status", Duration::ZERO).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));

        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(Ok(vec![b'x'; usize::try_from(MAX_BYTES).unwrap() + 1]))
            .unwrap();
        let error = receive_stderr(&receiver, "status", Duration::from_secs(1)).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::OutputLimit)
        ));
    }
}

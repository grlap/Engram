//! One fixed home-wide ring, serialized between cooperating processes.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub(super) const FILE_BYTES: u64 = 1_048_576;
const FILES: usize = 4;

pub(super) trait Sink: Send {
    fn append(&self, line: &[u8]) -> io::Result<()>;
}

pub(super) struct Ring {
    home: PathBuf,
}

// Closing alone can leave the lock held by a descriptor inherited between
// fork and exec. Release the completed critical section explicitly instead.
struct AppendLock {
    file: File,
    unlock_on_drop: bool,
}

impl AppendLock {
    fn release(mut self) -> io::Result<()> {
        self.unlock_on_drop = false;
        self.file.unlock()
    }
}

impl Drop for AppendLock {
    fn drop(&mut self) {
        if self.unlock_on_drop {
            // Error exits preserve their original error; unwind cleanup must
            // not panic. Closing remains the fallback if unlock itself fails.
            let _ = self.file.unlock();
        }
    }
}

impl Ring {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
        }
    }

    fn name(index: usize) -> String {
        format!("engram-{index}.jsonl")
    }
}

impl Sink for Ring {
    fn append(&self, line: &[u8]) -> io::Result<()> {
        self.append_observing_lock(line, |_| {})
    }
}

impl Ring {
    pub(super) fn append_durable(&self, line: &[u8], acquired: impl FnOnce()) -> io::Result<()> {
        self.append_with_sync(line, |_| acquired(), true)
    }

    fn append_observing_lock(&self, line: &[u8], acquired: impl FnOnce(&File)) -> io::Result<()> {
        self.append_with_sync(line, acquired, false)
    }

    fn append_with_sync(
        &self,
        line: &[u8],
        acquired: impl FnOnce(&File),
        durable: bool,
    ) -> io::Result<()> {
        if line.len() > super::MAX_RECORD_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Retain the parent and child capabilities until every file is closed.
        // No-follow opens close the metadata/open race for owned destinations.
        let home = Dir::open_ambient_dir(&self.home, ambient_authority())?;
        let directory = match home.open_dir_nofollow("diagnostics") {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match home.create_dir("diagnostics") {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                home.open_dir_nofollow("diagnostics")?
            }
            Err(error) => return Err(error),
        };
        let lock_file = open(&directory, "engram.lock", false)?;
        lock_file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
            fs::TryLockError::Error(error) => error,
        })?;
        let lock = AppendLock {
            file: lock_file,
            unlock_on_drop: true,
        };
        acquired(&lock.file);
        if lock.file.metadata()?.len() != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for index in 0..FILES {
            check(&directory, &Self::name(index))?;
        }
        let mut file = open(&directory, &Self::name(0), false)?;
        let length = repair_tail(&mut file)?;
        for index in 0..FILES {
            if directory
                .metadata(Self::name(index))
                .is_ok_and(|metadata| metadata.len() > FILE_BYTES)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        if length.saturating_add(line.len() as u64) > FILE_BYTES {
            drop(file);
            match directory.remove_file(Self::name(FILES - 1)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            for index in (0..FILES - 1).rev() {
                match directory.rename(Self::name(index), &directory, Self::name(index + 1)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            file = open(&directory, &Self::name(0), true)?;
        }
        let before = file.seek(SeekFrom::End(0))?;
        if let Err(error) = write_record(&mut file, line) {
            // Avoid appending after a failed partial record. A crashed writer's
            // torn tail is bounded and repaired under the same lock next time.
            let _ = file.set_len(before);
            return Err(error);
        }
        if durable {
            crate::durability::sync_file(&file)?;
        }
        drop(file);
        lock.release()
    }
}

#[cfg(all(test, unix))]
mod lock_lifetime_tests {
    use super::{File, Ring, fs, io};
    use std::cell::RefCell;

    #[test]
    fn append_releases_lock_while_a_duplicate_descriptor_remains_open() {
        for outcome in ["success", "metadata", "layout", "unwind"] {
            let home = crate::test_support::temp_home().unwrap();
            let directory = home.path().join("diagnostics");
            fs::create_dir(&directory).unwrap();
            if outcome == "metadata" {
                fs::write(directory.join("engram.lock"), b"invalid lock bytes").unwrap();
            } else if outcome == "layout" {
                fs::create_dir(directory.join("engram-1.jsonl")).unwrap();
            }
            let duplicate = RefCell::new(None);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Ring::new(home.path()).append_observing_lock(b"{}\n", |lock| {
                    *duplicate.borrow_mut() = Some(lock.try_clone().unwrap());
                    let contender = File::options()
                        .read(true)
                        .write(true)
                        .open(directory.join("engram.lock"))
                        .unwrap();
                    assert!(matches!(
                        contender.try_lock(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                    assert_ne!(outcome, "unwind", "injected unwind after acquisition");
                })
            }));
            match outcome {
                "success" => result.unwrap().unwrap(),
                "metadata" => assert_eq!(
                    result.unwrap().unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                ),
                "layout" => assert_eq!(
                    result.unwrap().unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                ),
                "unwind" => assert!(result.is_err()),
                _ => unreachable!(),
            }
            // A distinct open description must acquire even while the duplicate
            // of the completed append's description remains alive.
            assert!(duplicate.borrow().is_some());
            let contender = File::options()
                .read(true)
                .write(true)
                .open(directory.join("engram.lock"))
                .unwrap();
            contender
                .try_lock()
                .unwrap_or_else(|error| panic!("lock retained after {outcome}: {error}"));
            contender.unlock().unwrap();
            drop(duplicate.into_inner());
        }
    }
}

pub(super) fn write_record(writer: &mut impl Write, line: &[u8]) -> io::Result<()> {
    writer.write_all(line)?;
    writer.flush()
}

fn check(directory: &Dir, name: &str) -> io::Result<()> {
    let metadata = match directory.symlink_metadata(name) {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

// On macOS/APFS, concurrent `openat(..., O_CREAT | O_NOFOLLOW)` calls for a
// newly created file (such as `engram.lock`) can return a spurious `ENOENT`
// (`NotFound`) to a racing process. Retry a bounded number of times for
// non-exclusive `O_CREAT` opens, re-checking symlink/file-type invariants on
// every attempt so a deleted directory or hostile replacement still fails
// closed.
fn retry_creat_not_found<T>(mut open: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const MAX_ATTEMPTS: usize = 3;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match open() {
            Err(error) if error.kind() == io::ErrorKind::NotFound && attempt < MAX_ATTEMPTS => {}
            result => return result,
        }
    }
}

fn open(directory: &Dir, name: &str, create_new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).follow(FollowSymlinks::No);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsSyncExt;
        options.nonblock(true);
    }
    let open_once = || {
        check(directory, name)?;
        Ok(directory.open_with(name, &options)?.into_std())
    };
    let file = if create_new {
        open_once()?
    } else {
        retry_creat_not_found(open_once)?
    };
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn repair_tail(file: &mut File) -> io::Result<u64> {
    let length = file.metadata()?.len();
    if length > FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if length == 0 {
        return Ok(0);
    }
    let take = length.min(super::MAX_RECORD_BYTES as u64);
    file.seek(SeekFrom::Start(length - take))?;
    let mut tail = vec![0; usize::try_from(take).map_err(|_| io::ErrorKind::InvalidData)?];
    file.read_exact(&mut tail)?;
    if tail.last() == Some(&b'\n') {
        return Ok(length);
    }
    let end = tail
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(length - take, |index| length - take + index as u64 + 1);
    if end != 0 && !tail.contains(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file.set_len(end)?;
    Ok(end)
}

#[cfg(test)]
mod creat_retry_tests {
    use super::{io, retry_creat_not_found};

    #[test]
    fn transient_not_found_retries_and_succeeds() {
        let mut attempts = 0;
        let value = retry_creat_not_found(|| {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::from(io::ErrorKind::NotFound))
            } else {
                Ok("opened")
            }
        })
        .unwrap();
        assert_eq!(value, "opened");
        assert_eq!(attempts, 3);
    }

    #[test]
    fn persistent_not_found_fails_closed_after_bounded_retries() {
        let mut attempts = 0;
        let error = retry_creat_not_found::<()>(|| {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn non_not_found_errors_fail_immediately_without_retry() {
        for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::PermissionDenied] {
            let mut attempts = 0;
            let error = retry_creat_not_found::<()>(|| {
                attempts += 1;
                Err(io::Error::from(kind))
            })
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(attempts, 1);
        }
    }
}

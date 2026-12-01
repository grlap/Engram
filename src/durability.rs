//! Central durability boundary for disk flushes and SQLite synchronous settings.
//!
//! Release builds always flush files with `sync_all()` and keep SQLite
//! `PRAGMA synchronous = NORMAL` / `FULL`. Ephemeral test fixtures skip
//! physical disk flushes by default in unit tests (`#[cfg(test)]`) and in
//! debug builds when the test harness sets `ENGRAM_TEST_EPHEMERAL_IO=1`.

use std::io;

/// A file handle that can be flushed to durable storage.
pub trait SyncableFile {
    /// Flush file contents and metadata to durable storage.
    ///
    /// # Errors
    /// Propagates the underlying OS flush error.
    fn sync_durable(&self) -> io::Result<()>;
}

impl SyncableFile for std::fs::File {
    #[allow(clippy::disallowed_methods)]
    fn sync_durable(&self) -> io::Result<()> {
        self.sync_all()
    }
}

impl SyncableFile for cap_std::fs::File {
    #[allow(clippy::disallowed_methods)]
    fn sync_durable(&self) -> io::Result<()> {
        self.sync_all()
    }
}

#[cfg(test)]
thread_local! {
    static FORCE_REAL_DURABILITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `operation` with real OS disk flushes enabled even in unit tests.
#[cfg(test)]
pub fn with_real_durability<T>(operation: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_REAL_DURABILITY.with(|flag| flag.set(self.0));
        }
    }
    let previous = FORCE_REAL_DURABILITY.with(|flag| flag.replace(true));
    let _reset = Reset(previous);
    operation()
}

#[cfg(test)]
fn ephemeral_test_io_with_env(
    force_real: bool,
    env_real_durability: Option<&std::ffi::OsStr>,
) -> bool {
    !force_real && env_real_durability != Some(std::ffi::OsStr::new("1"))
}

/// Returns `true` when ephemeral test I/O is active. Always `false` in release builds.
#[must_use]
pub fn ephemeral_test_io() -> bool {
    #[cfg(not(any(test, debug_assertions)))]
    {
        false
    }
    #[cfg(test)]
    {
        ephemeral_test_io_with_env(
            FORCE_REAL_DURABILITY.with(std::cell::Cell::get),
            std::env::var_os("ENGRAM_TEST_REAL_DURABILITY").as_deref(),
        )
    }
    #[cfg(all(not(test), debug_assertions))]
    {
        std::env::var_os("ENGRAM_TEST_EPHEMERAL_IO").as_deref() == Some(std::ffi::OsStr::new("1"))
    }
}

/// Flushes a file to durable storage unless ephemeral test I/O is active.
///
/// # Errors
/// Propagates the underlying OS flush error when durability is active.
pub fn sync_file<F: SyncableFile + ?Sized>(file: &F) -> io::Result<()> {
    if ephemeral_test_io() {
        return Ok(());
    }
    file.sync_durable()
}

/// SQLite `PRAGMA synchronous` statement for ordinary store connections.
#[must_use]
pub fn sqlite_synchronous_normal() -> &'static str {
    if ephemeral_test_io() {
        "PRAGMA synchronous = OFF;"
    } else {
        "PRAGMA synchronous = NORMAL;"
    }
}

/// SQLite `PRAGMA synchronous` statement for full-durability operations.
#[must_use]
pub fn sqlite_synchronous_full() -> &'static str {
    if ephemeral_test_io() {
        "PRAGMA synchronous = OFF;"
    } else {
        "PRAGMA synchronous = FULL;"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_tests_default_to_ephemeral_io_and_allow_real_durability_opt_in() {
        assert!(ephemeral_test_io_with_env(false, None));
        assert!(ephemeral_test_io_with_env(
            false,
            Some(std::ffi::OsStr::new("0"))
        ));
        assert!(!ephemeral_test_io_with_env(
            false,
            Some(std::ffi::OsStr::new("1"))
        ));
        assert!(!ephemeral_test_io_with_env(true, None));

        let initial_ephemeral = ephemeral_test_io();
        let initial_normal = sqlite_synchronous_normal();
        let initial_full = sqlite_synchronous_full();

        with_real_durability(|| {
            assert!(!ephemeral_test_io());
            assert_eq!(sqlite_synchronous_normal(), "PRAGMA synchronous = NORMAL;");
            assert_eq!(sqlite_synchronous_full(), "PRAGMA synchronous = FULL;");
        });

        assert_eq!(ephemeral_test_io(), initial_ephemeral);
        assert_eq!(sqlite_synchronous_normal(), initial_normal);
        assert_eq!(sqlite_synchronous_full(), initial_full);
    }
}

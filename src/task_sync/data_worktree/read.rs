//! A command's read-only phases share one freshly admitted selection.

use super::{DataWorktree, Result};
use std::path::{Path, PathBuf};

mod sealed {
    use super::{DataWorktree, Result};
    use std::path::{Path, PathBuf};

    pub trait ReadSelection {
        fn check_read(&self) -> Result<()>;
        fn select_read_folder(&self, path: &Path) -> Result<PathBuf>;
    }

    impl ReadSelection for DataWorktree {
        fn check_read(&self) -> Result<()> {
            self.revalidate()
        }

        fn select_read_folder(&self, path: &Path) -> Result<PathBuf> {
            self.select_folder(path)
        }
    }

    impl ReadSelection for super::CommandRead {
        fn check_read(&self) -> Result<()> {
            Ok(())
        }

        fn select_read_folder(&self, path: &Path) -> Result<PathBuf> {
            self.data.select_admitted_folder(path)
        }
    }

    impl ReadSelection for super::AdmittedRead<'_> {
        fn check_read(&self) -> Result<()> {
            Ok(())
        }

        fn select_read_folder(&self, path: &Path) -> Result<PathBuf> {
            self.0.select_admitted_folder(path)
        }
    }
}

/// A read selection supplied by the standalone reader or its enclosing command.
///
/// Only the built-in selections implement this trait. Standalone readers keep
/// their before/after admission checks. A command scope keeps the exact HEAD it
/// admitted, and leaves checks before effects to the existing write owners.
pub trait ReadSelection: sealed::ReadSelection {
    /// The exact worktree and HEAD selected for these reads.
    fn worktree(&self) -> &DataWorktree;
}

impl ReadSelection for DataWorktree {
    fn worktree(&self) -> &DataWorktree {
        self
    }
}

/// Read-only work on one freshly admitted folder-command selection.
///
/// Effects take the [`DataWorktree`] and validate the expected basis before
/// changing files or applying a committed import.
pub struct CommandRead {
    data: DataWorktree,
}

impl CommandRead {
    /// Admit the project for the command's read phases.
    ///
    /// # Errors
    /// Refuses a mismatched project or unsafe data worktree.
    pub fn observe_project(
        marker: &Path,
        project: &crate::ProjectId,
        branch: &str,
    ) -> Result<Self> {
        Ok(Self {
            data: DataWorktree::observe_project(marker, project, branch)?,
        })
    }

    /// Select the fixed `.engram` folder under the already-admitted checkout
    /// without repeating HEAD revalidation.
    ///
    /// # Errors
    /// Refuses parent traversal, foreign folders, or unsafe checkout links.
    pub fn select_folder(&self, path: &Path) -> Result<PathBuf> {
        self.data.select_admitted_folder(path)
    }
}

impl ReadSelection for CommandRead {
    fn worktree(&self) -> &DataWorktree {
        &self.data
    }
}

/// Borrowed operation-local read selection for an enclosing command or write
/// owner that has already admitted or revalidated this [`DataWorktree`].
pub(crate) struct AdmittedRead<'a>(pub(crate) &'a DataWorktree);

impl ReadSelection for AdmittedRead<'_> {
    fn worktree(&self) -> &DataWorktree {
        self.0
    }
}

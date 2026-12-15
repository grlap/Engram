//! Bind read-only observation to the caller's exact project marker.

use super::{DIRECTORY_NAME, DataWorktree, PrivateDirectory, Result};
use anyhow::{Context, ensure};
use std::path::{Path, PathBuf};

pub(super) fn code_for_project(marker: &Path, project: &crate::ProjectId) -> Result<PathBuf> {
    let marker = std::path::absolute(marker)?;
    let code = marker.parent().context("project marker has no parent")?;
    let directory = PrivateDirectory::open(code)?;
    let bytes = directory
        .read_bounded(
            Path::new(marker.file_name().context("project marker has no name")?),
            4096,
        )?
        .context("project marker missing")?;
    ensure!(
        std::str::from_utf8(&bytes)?.trim() == project.0,
        "selected project marker differs from project"
    );
    Ok(std::fs::canonicalize(code)?)
}

impl DataWorktree {
    /// Bind the dedicated checkout's commit for an operation that reads Git
    /// objects and never publishes or reads data from the index or worktree.
    ///
    /// # Errors
    /// Refuses unsafe project, checkout, or branch attribution.
    pub fn observe_committed_project(
        marker: &Path,
        project: &crate::ProjectId,
        branch: &str,
    ) -> Result<Self> {
        let code = code_for_project(marker, project)?;
        Self::observe_within(
            &code,
            &code.join(DIRECTORY_NAME),
            branch,
            super::Budget::PerQuery,
            false,
        )
    }

    /// Select only `.engram` directly inside this admitted data checkout.
    /// The directory may be absent for a first export; parent aliases and
    /// linked directories never select another publication location.
    ///
    /// # Errors
    /// Refuses another destination, parent traversal or linked directories.
    pub fn select_folder(&self, path: &Path) -> Result<PathBuf> {
        let selected = self.select_admitted_folder(path)?;
        self.revalidate()?;
        Ok(selected)
    }

    /// Select the folder from the command's existing worktree admission.
    /// The caller checks HEAD again before writing.
    ///
    /// # Errors
    /// Refuses another destination, parent traversal or linked directories.
    pub fn select_admitted_folder(&self, path: &Path) -> Result<PathBuf> {
        ensure!(
            !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
                && path.file_name() == Some(std::ffi::OsStr::new(".engram")),
            "task exchange requires .engram in the dedicated data worktree"
        );
        let path = std::path::absolute(path)?;
        let parent = path.parent().context("exchange directory has no parent")?;
        PrivateDirectory::open(parent)
            .context("task exchange requires .engram in the dedicated data worktree")?;
        ensure!(
            std::fs::canonicalize(parent)? == self.checkout,
            "task exchange requires .engram in the dedicated data worktree"
        );
        let selected = self.checkout.join(".engram");
        match std::fs::symlink_metadata(&selected) {
            Ok(metadata) => {
                if let Err(error) = PrivateDirectory::open(&selected) {
                    let permission_denied = error.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
                    });
                    let message = if metadata.file_type().is_dir() && permission_denied {
                        format!(
                            "failed to open task-sync directory {} (permission denied); verify directory permissions and retry",
                            selected.display()
                        )
                    } else if !metadata.file_type().is_dir() {
                        format!(
                            "failed to open task-sync directory {} (.engram must be an ordinary directory); preserve any loose files, replace the non-directory .engram entry with an ordinary directory (restoring the committed .engram directory from data HEAD if present, or committing the repair if data HEAD holds a non-directory), and retry",
                            selected.display()
                        )
                    } else {
                        format!(
                            "failed to open task-sync directory {}; verify directory permissions and ensure .engram is an ordinary directory (restoring the committed .engram directory from data HEAD if needed), then retry",
                            selected.display()
                        )
                    };
                    return Err(error.context(message));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(anyhow::Error::from(error).context(format!(
                    "failed to inspect task-sync directory {}; verify permissions and restore the committed .engram directory from data HEAD before retrying",
                    selected.display()
                )));
            }
        }
        Ok(selected)
    }

    /// Observe the fixed data checkout for an exact main-code project marker.
    /// Creates no checkout, lock, branch, index or retained artifact.
    ///
    /// # Errors
    /// Refuses another project, unsafe marker paths or unadmitted Git state.
    pub fn observe_project(
        marker: &Path,
        project: &crate::ProjectId,
        branch: &str,
    ) -> Result<Self> {
        let code = code_for_project(marker, project)?;
        Self::observe(&code, &code.join(DIRECTORY_NAME), branch)
    }
}

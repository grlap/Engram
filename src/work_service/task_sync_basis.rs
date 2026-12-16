//! Receiver-local diagnostics. Only the fields below may leave the store.

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::LocalWorkService;
use crate::{
    ObjectId, ProjectId, SqliteStore,
    storage::{FolderDisk, FolderHead, FolderHeadReason, StoreError},
    task_sync::{ledger, progress::ExportProfile},
};

/// A single snapshot of both note profiles in the selected local store.
/// Neither the database path nor the folder writer fingerprint identifies a store.
#[derive(Debug, Serialize)]
pub struct TaskSyncBasis {
    project_id: ProjectId,
    store_scope: &'static str,
    store_id: &'static str,
    memory_participation: &'static str,
    plain: Head,
    notes: Head,
}

impl TaskSyncBasis {
    /// A missing profile is an observation. A broken record is a failed lookup.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        !matches!(self.plain, Head::Inconsistent) && !matches!(self.notes, Head::Inconsistent)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Head {
    Missing,
    Inconsistent,
    Recorded {
        record_id: ObjectId,
        reason: FolderHeadReason,
        last_import_commit: Option<String>,
        disk: Disk,
        rewritten: bool,
        pending: usize,
        unexported: usize,
        exported: usize,
        written_files: usize,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Disk {
    Committed { comparison_commit: String },
    Written { from: String },
    Unbound,
}

impl Head {
    fn read(
        store: &SqliteStore,
        project: &ProjectId,
        include_notes: bool,
    ) -> Result<Self, StoreError> {
        let profile = ExportProfile {
            include_notes,
            origin_machine: None,
        };
        match store.task_sync_folder_head(project, &profile) {
            Ok(None) => Ok(Self::Missing),
            Ok(Some((id, head))) => Ok(Self::recorded(id, head)),
            Err(
                StoreError::InvalidWorkProjection(_)
                | StoreError::InvalidStoredKey(_)
                | StoreError::ObjectKindMismatch { .. }
                | StoreError::Json(_),
            ) => Ok(Self::Inconsistent),
            Err(error) => Err(error),
        }
    }

    fn recorded(record_id: ObjectId, head: FolderHead) -> Self {
        // The kind-checked folder pointer identifies a record, including legacy IDs.
        let last_import_commit = head.source.map(|source| source.commit);
        if last_import_commit
            .as_deref()
            .is_some_and(|id| ledger::oid(id).is_err())
        {
            return Self::Inconsistent;
        }
        let (disk, written_files) = match head.disk {
            FolderDisk::Committed { commit } if ledger::oid(&commit).is_ok() => (
                Disk::Committed {
                    comparison_commit: commit,
                },
                0,
            ),
            FolderDisk::Written { from, files } if ledger::oid(&from.commit).is_ok() => {
                (Disk::Written { from: from.commit }, files.len())
            }
            FolderDisk::Unbound => (Disk::Unbound, 0),
            FolderDisk::Written { .. } | FolderDisk::Committed { .. } => return Self::Inconsistent,
        };
        Self::Recorded {
            record_id,
            reason: head.reason,
            last_import_commit,
            disk,
            rewritten: head.rewritten,
            pending: head.pending.len(),
            unexported: head.unexported.len(),
            exported: head.exported.len(),
            written_files,
        }
    }
}

impl LocalWorkService {
    /// Inspect local receipt state without requiring exchange enrollment or opening Git.
    ///
    /// # Errors
    /// Fails if attribution is invalid or the existing store cannot be read.
    pub fn task_sync_basis(&self, now: DateTime<Utc>) -> Result<TaskSyncBasis, StoreError> {
        self.one_read_connection(|| {
            let store = self.read_store_at(now)?;
            Ok(TaskSyncBasis {
                project_id: self.project_id.clone(),
                store_scope: "selected_local_store",
                store_id: "unknown",
                // Task heads have no commit-bound proof of memory adoption.
                memory_participation: "unknown",
                plain: Head::read(&store, &self.project_id, false)?,
                notes: Head::read(&store, &self.project_id, true)?,
            })
        })
    }
}

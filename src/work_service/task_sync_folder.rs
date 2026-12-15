//! The folder route of the explicit task exchange: an export that carries
//! its basis, and an import against a destination basis the caller selects.

use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

use super::LocalWorkService;
use crate::{
    CanonicalObject, ProjectId,
    storage::{StoreError, TaskSyncFolderApply, TaskSyncFolderExport, TaskSyncImportResult},
    task_sync::{
        FORMAT, ProjectDocument, TaskSyncRefusal, TaskTree,
        directory::{DestinationBasis, FolderExchange},
        progress::{ExportProfile, documents_fingerprint},
    },
};

impl LocalWorkService {
    /// Captures both explicit folder components on the same read snapshot.
    ///
    /// # Errors
    /// Refuses missing opt-in, invalid profile or inconsistent stored planning.
    pub fn export_task_sync_folder_with_memories(
        &self,
        profile: &ExportProfile,
        selected: &std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        resolutions: &std::collections::BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        now: DateTime<Utc>,
    ) -> Result<
        (
            TaskSyncFolderExport,
            crate::task_sync::memories::ExportOutcome,
        ),
        StoreError,
    > {
        self.require_task_sync_enabled()?;
        self.read_store_at(now)?
            .export_task_sync_folder_with_memories(&self.project_id, profile, selected, resolutions)
    }

    /// Exports shared planning for a Git folder from one read snapshot,
    /// together with the basis this host keeps for its next import.
    ///
    /// # Errors
    ///
    /// Refuses a missing opt-in, invalid disclosure options, an inconsistent
    /// exchange baseline and shared state that forms no valid task tree.
    pub fn export_task_sync_folder(
        &self,
        profile: &ExportProfile,
        now: DateTime<Utc>,
    ) -> Result<TaskSyncFolderExport, StoreError> {
        self.require_task_sync_enabled()?;
        self.read_store_at(now)?
            .export_task_sync_folder(&self.project_id, profile)
    }

    /// Plans one folder export on one snapshot: the named bootstrap when no
    /// folder head is recorded, otherwise only the tasks changed since it.
    ///
    /// # Errors
    ///
    /// Refuses a missing opt-in and every refusal of the storage plan.
    pub fn plan_task_sync_folder_export(
        &self,
        profile: &ExportProfile,
        rebuild: bool,
        now: DateTime<Utc>,
    ) -> Result<crate::storage::FolderExportPlan, StoreError> {
        self.require_task_sync_enabled()?;
        self.read_store_at(now)?
            .plan_task_sync_folder_export(&self.project_id, profile, rebuild)
    }

    /// [`Self::plan_task_sync_folder_export`] and the memory component's
    /// capture on one snapshot.
    ///
    /// # Errors
    ///
    /// Refuses a missing opt-in and every refusal of the plan or the capture.
    pub fn plan_task_sync_folder_export_with_memories(
        &self,
        profile: &ExportProfile,
        rebuild: bool,
        selected: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        resolutions: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        now: DateTime<Utc>,
    ) -> Result<
        (
            crate::storage::FolderExportPlan,
            crate::task_sync::memories::ExportOutcome,
        ),
        StoreError,
    > {
        self.require_task_sync_enabled()?;
        self.read_store_at(now)?
            .plan_task_sync_folder_export_with_memories(
                &self.project_id,
                profile,
                rebuild,
                selected,
                resolutions,
            )
    }

    /// The recorded folder head of this project under `profile`, if any.
    ///
    /// # Errors
    ///
    /// Refuses a missing opt-in and a damaged projected head.
    pub fn task_sync_folder_head(
        &self,
        profile: &ExportProfile,
        now: DateTime<Utc>,
    ) -> Result<Option<(crate::ObjectId, crate::storage::FolderHead)>, StoreError> {
        self.require_task_sync_enabled()?;
        self.read_store_at(now)?
            .task_sync_folder_head(&self.project_id, profile)
    }

    /// Records the next folder head if its predecessor is still current.
    ///
    /// # Errors
    ///
    /// Refuses a read-only service, a missing opt-in, another project and a
    /// moved head.
    pub fn record_task_sync_folder_head(
        &self,
        head: &crate::storage::FolderHead,
        now: DateTime<Utc>,
    ) -> Result<crate::ObjectId, StoreError> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        if head.project_id != self.project_id {
            return Err(TaskSyncRefusal::OriginMismatch
                .invalid("task folder head belongs to another project"));
        }
        self.lock_store_at(now)?.record_task_sync_folder_head(head)
    }

    /// Applies a resolved folder against the destination basis the caller
    /// selected, never against the basis the folder itself carries. The note
    /// selection is shared by both hosts; the origin-machine alias is
    /// host-local, so the destination is compared under its own basis
    /// profile. A dry run performs the whole application under the same
    /// idempotency key and rolls it back.
    ///
    /// # Errors
    ///
    /// Refuses a read-only service, a missing opt-in, a basis for another
    /// project or note selection, local planning changed since the basis, and
    /// every refusal of the folder application itself.
    pub fn import_task_sync_folder(
        &self,
        folder: &FolderExchange,
        basis: &DestinationBasis,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<TaskSyncImportResult, StoreError> {
        Ok(self
            .import_task_sync_folder_with_memories(
                folder,
                basis,
                &BTreeMap::default(),
                &BTreeMap::default(),
                dry_run,
                now,
            )?
            .tasks)
    }

    /// Imports task targets and the explicitly selected memory component on
    /// the same connection/transaction, including a single final dry-run rollback.
    ///
    /// # Errors
    /// Refuses the same admission/basis failures as task-only import and an
    /// invalid memory manifest; individual key refusals remain visible.
    pub fn import_task_sync_folder_with_memories(
        &self,
        folder: &FolderExchange,
        basis: &DestinationBasis,
        memories: &std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        options: &std::collections::BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<crate::task_sync::memories::FolderImportOutcome, StoreError> {
        self.import_task_sync_folder_with_head(
            (&folder.tree, &folder.profile),
            basis,
            memories,
            options,
            dry_run,
            now,
            None,
            || Ok(()),
        )
        .map(|(outcome, _)| outcome)
    }

    /// [`Self::import_task_sync_folder_with_memories`], recording `head`'s
    /// folder head in the import's own transaction when one is given; a dry
    /// run records none.
    #[allow(
        clippy::too_many_arguments,
        reason = "the complete import's own inputs beside the folder head it records"
    )]
    pub(super) fn import_task_sync_folder_with_head<E: From<StoreError>>(
        &self,
        (tree, folder_profile): (&crate::task_sync::TaskTree, &ExportProfile),
        basis: &DestinationBasis,
        memories: &std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        options: &std::collections::BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        dry_run: bool,
        now: DateTime<Utc>,
        head: Option<CompleteHead<'_>>,
        check_tip: impl FnOnce() -> Result<(), E>,
    ) -> Result<
        (
            crate::task_sync::memories::FolderImportOutcome,
            Option<crate::storage::FolderHead>,
        ),
        E,
    > {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        let profile = match basis {
            DestinationBasis::Recorded(recorded) => {
                if recorded.project_id != self.project_id {
                    return Err(TaskSyncRefusal::OriginMismatch
                        .invalid("task folder basis belongs to another project")
                        .into());
                }
                if recorded.profile.include_notes != folder_profile.include_notes {
                    return Err(TaskSyncRefusal::DivergentPlanning
                        .invalid("task folder basis note selection differs from the folder's")
                        .into());
                }
                recorded.profile.clone()
            }
            DestinationBasis::Empty => folder_profile.clone(),
        };
        let comparison = head.as_ref().and_then(|head| head.comparison);
        let resolve_basis = || -> Result<String, StoreError> {
            let DestinationBasis::Recorded(recorded) = basis else {
                // An empty destination exports nothing under any alias.
                return empty_export_basis(&self.project_id, folder_profile);
            };
            // The basis is this host's recorded folder head with nothing
            // changed since it. Its root and fingerprint include held
            // tasks' incoming bytes, so it is compared with the head, not
            // with local planning, whichever basis it carries.
            let independent_only = if let Some(comparison) = comparison {
                let current = self
                    .read_store_at(now)?
                    .export_task_sync_folder(&self.project_id, &recorded.profile)?;
                let previous = comparison
                    .tasks
                    .iter()
                    .map(|task| (task.id, task))
                    .collect::<std::collections::HashMap<_, _>>();
                let same = current.tree.project == comparison.project
                    && current.tree.tasks.len() == comparison.tasks.len()
                    && current.tree.tasks.iter().all(|task| {
                        previous.get(&task.id).is_some_and(|before| {
                            crate::task_sync::shared::governing_equal(before, task)
                        })
                    });
                same.then_some(current.export_basis)
            } else {
                None
            };
            let unchanged = match &recorded.incremental {
                // The proof that nothing changed and the fingerprint it
                // accepts are read on one snapshot, so a revision made
                // between them is never accepted as the old basis; the
                // write still compares that fingerprint with planning.
                Some(incremental) => self.read_store_at(now)?.work_read_snapshot(|store| {
                    let unchanged_head = store
                        .task_sync_folder_head(&self.project_id, &recorded.profile)?
                        .is_some_and(|(_, head)| {
                            head.inventory_root == incremental.inventory_root
                                && head.task_count == incremental.task_count
                                && head.cut == incremental.cut
                        })
                        && store
                            .plan_task_sync_folder_export(
                                &self.project_id,
                                &recorded.profile,
                                false,
                            )
                            .is_ok_and(|plan| plan.changes.is_empty());
                    unchanged_head
                        .then(|| {
                            store
                                .export_task_sync_folder(&self.project_id, &recorded.profile)
                                .map(|current| current.export_basis)
                        })
                        .transpose()
                })?,
                None => None,
            };
            let export_basis = match (
                independent_only.or(unchanged),
                &recorded.export_basis,
                &recorded.incremental,
            ) {
                (Some(current), _, _) => current,
                (None, Some(export_basis), _) => export_basis.clone(),
                // An incremental export records its membership root, not
                // the complete fingerprint. The complete route reads every
                // task anyway, so it proves the destination still has that
                // membership and compares by the fingerprint it computes.
                (None, None, Some(incremental)) => {
                    let current = self
                        .read_store_at(now)?
                        .export_task_sync_folder(&self.project_id, &recorded.profile)?;
                    let root = current.tree.tasks.iter().try_fold(
                        crate::task_sync::inventory::InventoryRoot::ZERO,
                        crate::task_sync::inventory::InventoryRoot::including,
                    )?;
                    if root != incremental.inventory_root
                        || current.tree.tasks.len() as u64 != incremental.task_count
                    {
                        return Err(TaskSyncRefusal::DivergentPlanning.invalid(
                            "local planning changed since this host's own export named by --basis",
                        ));
                    }
                    current.export_basis
                }
                (None, None, None) => {
                    return Err(
                        TaskSyncRefusal::InvalidGraph.invalid("task folder basis carries no basis")
                    );
                }
            };
            Ok(export_basis)
        };
        // If the envelope carries an incremental basis, live planning may
        // supply a different fingerprint than the one the envelope carries.
        // Use the original basis for receipt identity and resolve only on a miss.
        let saved_identity = match (basis, &head) {
            (DestinationBasis::Recorded(recorded), Some(_)) if recorded.incremental.is_some() => {
                let saved = CanonicalObject::freeze(&(
                    &recorded.project_id,
                    &recorded.profile,
                    &recorded.export_basis,
                    &recorded.incremental,
                    recorded.memory_capable,
                ))?;
                Some(format!("saved-envelope:{}", saved.key().as_str()))
            }
            _ => None,
        };
        let delayed_basis: Option<&dyn Fn() -> Result<String, StoreError>> =
            saved_identity.as_ref().map(|_| &resolve_basis as _);
        let export_basis = match saved_identity {
            Some(identity) => identity,
            None => resolve_basis()?,
        };
        let actor = self.actor("task-sync:import", "import reported task planning state");
        let request = TaskSyncFolderApply {
            project: &self.project_id,
            actor: &actor,
            tree,
            export_basis: &export_basis,
            profile: &profile,
            complete: true,
            now,
        };
        // The request's serialization omits its time. A complete folder
        // import scopes this key to the admitted Git tip and predecessor.
        let key = format!(
            "task-sync-folder:{}",
            CanonicalObject::freeze(&request)?.key().as_str()
        );
        let mut store = self.lock_store_at(now)?;
        match head {
            Some(head) => {
                let applied = store.apply_task_sync_folder_complete_checked(
                    crate::storage::FolderCompleteApply {
                        apply: request,
                        idempotency_key: &key,
                        previous: head.previous,
                        commit: head.commit,
                        inventory_root: head.inventory_root,
                        task_count: head.task_count,
                        task_bytes: head.task_bytes,
                        rebuild: head.rebuild,
                        memories,
                        memory_options: options,
                    },
                    head.confirmation,
                    head.owned_rebuild_basis.as_ref(),
                    matches!(basis, DestinationBasis::Empty).then_some(
                        crate::task_sync::data_worktree::saved_basis_import_command(
                            head.include_memories,
                        ),
                    ),
                    delayed_basis,
                    head.uncertain_notes,
                    head.include_memories,
                    dry_run,
                    check_tip,
                )?;
                Ok((
                    crate::task_sync::memories::FolderImportOutcome {
                        tasks: applied.result,
                        memories: applied.memories,
                        memory_partial: applied.memory_partial,
                    },
                    applied.head,
                ))
            }
            None => Ok((
                store.apply_task_sync_folder_with_memories_checked(
                    request, &key, memories, options, dry_run, None, check_tip,
                )?,
                None,
            )),
        }
    }
}

/// The folder head a complete import records in its own transaction.
pub(super) struct CompleteHead<'a> {
    pub include_memories: bool,
    pub previous: Option<&'a crate::ObjectId>,
    pub confirmation: Option<&'a crate::storage::FolderExportConfirmation>,
    pub owned_rebuild_basis: Option<crate::storage::OwnedRebuildSource<'a>>,
    pub uncertain_notes: &'a BTreeMap<crate::WorkId, BTreeSet<crate::ObjectId>>,
    pub comparison: Option<&'a TaskTree>,
    pub commit: Option<String>,
    pub inventory_root: crate::task_sync::inventory::InventoryRoot,
    pub task_count: u64,
    pub task_bytes: u64,
    pub rebuild: bool,
}

/// The basis of a destination that holds no shared planning: the
/// fingerprint of the empty export it would make under `profile`. It is
/// built from nothing, never read from the store, so the applying
/// transaction's comparison is what proves the destination empty.
fn empty_export_basis(project: &ProjectId, profile: &ExportProfile) -> Result<String, StoreError> {
    let empty = TaskTree {
        project: ProjectDocument {
            format: FORMAT.into(),
            project_id: project.clone(),
            notes_included: profile.include_notes,
        },
        tasks: Vec::new(),
    };
    Ok(documents_fingerprint(&empty.folder_documents()?))
}

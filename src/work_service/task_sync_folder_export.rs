//! The ordinary folder export: incremental from the recorded folder head, or
//! the named bootstrap or rebuild of the complete folder.
//!
//! One export or import holds the data worktree's folder lock throughout.
//! Every route plans on one snapshot, proves the folder on disk is the
//! recorded head's, retains its exact file operations with each path's
//! preimage, records the next folder head while its predecessor is still
//! current, and only then touches the folder. An interrupted publication is
//! finished by the next export or import when its head was recorded and every
//! path it writes is still at its preimage or already published, and dropped
//! when its head was not recorded.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::LocalWorkService;
use crate::{
    ObjectId, ProjectId, WorkId,
    storage::{
        FolderDisk, FolderExportConfirmation, FolderExportPlan, FolderExportTarget, FolderHead,
        FolderHeadReason, FolderSource,
    },
    task_sync::{
        self, TaskDocument, TaskSyncRefusal, TaskTree,
        data_worktree::{AdmittedRead, DataWorktree, ReadSelection},
        directory::{self, ExportParent, FolderWrite, INCREMENTAL_FORMAT, IncrementalBasis},
        file_lock::HeldLock,
        git::ExportParentPaths,
        inventory::InventoryRoot,
        memories::{
            ExportOutcome, ImportOptions, KeyHistory,
            directory::{self as memory_directory, PublicationLock},
        },
        notes::NoteOmissions,
        progress::ExportProfile,
        setup::PrivateDirectory,
    },
};

/// The data worktree's folder lock: one export or import at a time, from
/// recovering an interrupted publication to publishing the next.
pub(super) struct FolderLock {
    _lock: HeldLock,
}

/// Take the folder lock without waiting.
///
/// # Errors
/// Refuses while another export or import holds it, and I/O failures.
pub(super) fn lock_folder(data: &DataWorktree) -> Result<FolderLock> {
    let lock_path = data.git_directory.join("engram-task-sync-folder.lock");
    let admin = PrivateDirectory::open(&data.git_directory).with_context(|| {
        format!(
            "failed to open Git admin directory {} for task-sync folder publication lock; verify data-worktree Git directory permissions and retry",
            data.git_directory.display()
        )
    })?;
    let file = match admin.open_lock_file(Path::new("engram-task-sync-folder.lock")) {
        Ok(file) => file,
        Err(error) => {
            let non_file = matches!(
                admin.dir().symlink_metadata("engram-task-sync-folder.lock"),
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file()
            ) || error.to_string().contains("reparse point");
            if non_file {
                return Err(error.context(format!(
                    "task-sync folder publication lock {} is obstructed by a non-file entry (directory or symlink); move or remove that obstruction at that path and retry",
                    lock_path.display()
                )));
            }
            return Err(error.context(format!(
                "failed to open or create task-sync folder publication lock {}; verify Git admin directory permissions and retry",
                lock_path.display()
            )));
        }
    };
    // Only contention is reported as busy; a lock the filesystem cannot take
    // fails with its own I/O error, which no retry clears.
    let lock = HeldLock::try_acquire(file).map_err(|error| -> anyhow::Error {
        match error {
            std::fs::TryLockError::WouldBlock => TaskSyncRefusal::FolderBusy
                .invalid(
                    "task-sync folder publication lock is held because another task-sync export or import is running on this data worktree; wait for it to finish and retry",
                )
                .into(),
            std::fs::TryLockError::Error(error) => anyhow::Error::from(error).context(format!(
                "locking the data worktree's task-sync folder publication lock at {}; verify file-locking access and retry",
                lock_path.display()
            )),
        }
    })?;
    Ok(FolderLock { _lock: lock })
}

/// What one folder export did.
#[derive(Debug, Serialize)]
pub struct FolderExportReceipt {
    /// `bootstrap`, `rebuild`, `incremental` or `unchanged`.
    pub route: &'static str,
    pub notes_included: bool,
    pub inventory_root: InventoryRoot,
    pub task_count: u64,
    /// The complete folder's ordered fingerprint, written by the bootstrap and
    /// a rebuild only: the basis of a complete import.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_basis: Option<String>,
    /// Task files written and removed; an unchanged file is not rewritten.
    pub written: usize,
    pub removed: usize,
    /// Tasks the last import held whose other-host edit a rebuild replaced
    /// with this host's version, so that replacement is never silent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub superseded: Vec<WorkId>,
    pub omissions: NoteOmissions,
    pub activity_omissions: NoteOmissions,
    /// The bytes the folder's task files hold once this export is written,
    /// so that the memory component is published without reading them.
    #[serde(skip)]
    pub task_bytes: u64,
}

/// The memory component an export includes: captured on the task plan's own
/// snapshot, so both components describe one store state, and admitted
/// before any file is written.
pub struct FolderMemoryExport<'a> {
    pub selected: &'a BTreeMap<String, task_sync::memories::KeyHistory>,
    pub resolutions: &'a BTreeMap<String, task_sync::memories::ImportOptions>,
    /// In recovery, whether the retained component matches the admitted Git
    /// basis. Check after routing the owned journal's recovery remedy.
    pub recovery_basis_matches: Option<bool>,
    /// Runs every memory admission check on the captured component and
    /// returns the admitted component without publishing it.
    pub admit: Box<
        dyn FnOnce(task_sync::memories::ExportOutcome) -> Result<FolderMemoryAdmission<'a>> + 'a,
    >,
}

impl<'a> FolderMemoryExport<'a> {
    /// Prepare the on-disk memory publication for a combined folder export.
    ///
    /// # Errors
    /// Refuses an unreadable retained recovery basis. The admission callback
    /// also refuses invalid or unsafe memory component changes.
    pub fn publication(
        selection: &'a impl ReadSelection,
        project: &'a ProjectId,
        basis: &'a BTreeMap<String, KeyHistory>,
        held: &'a PublicationLock,
        resolutions: &'a BTreeMap<String, ImportOptions>,
        recovery: Option<&'a Path>,
        admitted: &'a mut Option<ExportOutcome>,
    ) -> Result<Self> {
        Self::publication_inner(
            selection,
            project,
            basis,
            None,
            held,
            resolutions,
            recovery,
            admitted,
        )
    }

    /// [`Self::publication`] reusing the exact committed memory file bytes read
    /// in the same Git snapshot batch, so byte checks on heads and retiring
    /// revisions need no per-key Git queries.
    ///
    /// # Errors
    /// As [`Self::publication`].
    pub fn publication_with_basis(
        selection: &'a impl ReadSelection,
        project: &'a ProjectId,
        basis: &'a memory_directory::CommittedBasis,
        held: &'a PublicationLock,
        resolutions: &'a BTreeMap<String, ImportOptions>,
        recovery: Option<&'a Path>,
        admitted: &'a mut Option<ExportOutcome>,
    ) -> Result<Self> {
        Self::publication_inner(
            selection,
            project,
            basis.histories(),
            Some(basis.blobs()),
            held,
            resolutions,
            recovery,
            admitted,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publication_inner(
        selection: &'a impl ReadSelection,
        project: &'a ProjectId,
        basis: &'a BTreeMap<String, KeyHistory>,
        committed_blobs: Option<&'a BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
        held: &'a PublicationLock,
        resolutions: &'a BTreeMap<String, ImportOptions>,
        recovery: Option<&'a Path>,
        admitted: &'a mut Option<ExportOutcome>,
    ) -> Result<Self> {
        let data = selection.worktree();
        let recovery_basis_matches = recovery
            .map(|retained| memory_directory::read_basis(retained).map(|keys| keys == *basis))
            .transpose()?;
        Ok(Self {
            selected: basis,
            resolutions,
            recovery_basis_matches,
            admit: Box::new(move |captured| {
                let mut complete = basis.clone();
                complete.extend(captured.keys.clone());
                let recovering = recovery.is_some();
                let bytes = memory_directory::preflight_component_with_blobs(
                    selection,
                    basis,
                    committed_blobs,
                    &complete,
                    recovering,
                    project,
                    None,
                )?;
                let files = memory_directory::publication_changes_with_blobs(
                    data,
                    basis,
                    committed_blobs,
                    &complete,
                    recovering,
                )?;
                if let Some(retained) = recovery {
                    directory::validate_memory_profile_staging_locked(selection, retained, held)?;
                }
                Ok(FolderMemoryAdmission {
                    bytes,
                    files,
                    clear_capability_staging: match recovery {
                        Some(retained) => Some(Box::new(move || {
                            directory::clear_memory_profile_staging_locked(data, retained, held)?;
                            Ok(())
                        })),
                        None => None,
                    },
                    publish: Box::new(move |task_bytes| {
                        memory_directory::write_admitted_with_blobs(
                            data,
                            basis,
                            committed_blobs,
                            &complete,
                            recovering,
                            held,
                            project,
                            usize::try_from(task_bytes)?,
                        )?;
                        *admitted = Some(captured);
                        Ok(())
                    }),
                })
            }),
        })
    }
}

/// The size and exact memory postimages admitted for combined export.
pub struct FolderMemoryAdmission<'a> {
    pub bytes: u64,
    pub files: BTreeMap<String, Option<String>>,
    /// Finish staging recovery after export admission and before the task
    /// writer publishes the replacement envelope.
    pub clear_capability_staging: Option<Box<dyn FnOnce() -> Result<()> + 'a>>,
    pub publish: Box<dyn FnOnce(u64) -> Result<()> + 'a>,
}

/// One planned folder: its files, membership, encoded size and disk state.
struct Planned {
    route: &'static str,
    files: Files,
    root: InventoryRoot,
    count: u64,
    task_bytes: u64,
    complete: Option<TaskTree>,
    disk: FolderDisk,
    /// The task files planning read, as it read them.
    read: Preimages,
}

enum RetainedExport {
    None,
    Pending(FolderWrite),
    Replay(FolderWrite, FolderHead),
    Confirm(FolderExportConfirmation, Option<ObjectId>),
}

enum OwnedExportSlot {
    Inactive,
    RebuildRequired(anyhow::Error),
    Unrecorded(anyhow::Error, Option<Box<FolderWrite>>),
    Current(Box<(FolderWrite, ObjectId, FolderHead)>),
}

impl LocalWorkService {
    /// Export shared planning into the data worktree's `.engram` folder.
    ///
    /// With a recorded folder head only the tasks changed since it are
    /// written, and the folder on disk must still be the one that head
    /// records. With none, the complete folder is written into an empty folder
    /// or over the same planning; with `rebuild`, over whatever the folder
    /// holds. Held tasks keep the other host's bytes, except that a rebuild
    /// writes this host's version of one whose planning changed here too.
    ///
    /// # Errors
    /// Refuses a read-only service, a missing opt-in, another running export
    /// or import, a bootstrap over other planning (remedy: import it first, or
    /// `--rebuild`), a folder that is not the recorded one (remedy: import the
    /// data branch's new commits first, or commit or restore the folder), a
    /// moved head, the candidate limits, every refusal of the plan, and unsafe
    /// or failed writes.
    ///
    /// An export that includes `memories` captures that component on the
    /// plan's snapshot and admits it before any write; its size counts
    /// against the folder's limit, and the envelope advertises it. A
    /// task-only export (`None`) refuses a folder that advertises it.
    pub fn export_task_sync_data_folder(
        &self,
        data: &DataWorktree,
        profile: &ExportProfile,
        rebuild: bool,
        memories: Option<FolderMemoryExport<'_>>,
        now: DateTime<Utc>,
    ) -> Result<FolderExportReceipt> {
        self.export_task_sync_data_folder_inner(data, profile, rebuild, memories, now)
    }

    #[allow(clippy::too_many_lines)]
    fn export_task_sync_data_folder_inner(
        &self,
        data: &DataWorktree,
        profile: &ExportProfile,
        rebuild: bool,
        memories: Option<FolderMemoryExport<'_>>,
        now: DateTime<Utc>,
    ) -> Result<FolderExportReceipt> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        let _lock = lock_folder(data)?;
        if !rebuild {
            FolderWrite::require_no_unowned_journal(data)?;
        }
        let dirty = data.folder_export_changes_admitted(true)?;
        let envelope = data.checkout.join(".engram").join("project.json");
        let recovery_basis_matches = memories
            .as_ref()
            .and_then(|memories| memories.recovery_basis_matches);
        let recovering = recovery_basis_matches.is_some();
        match &memories {
            None => {
                self.require_task_only_folder(data, "export", rebuild, now)?;
                directory::require_no_capability_staging(data)?;
            }
            Some(_) if !recovering => {
                directory::require_no_capability_staging(data)?;
                task_sync::memories::directory::require_no_pending_publication(data)?;
            }
            Some(_) => {}
        }
        let include_memories = memories.is_some();
        // Explicit replacement plans against the admitted worktree and does
        // not adopt or replay the previous proof.
        let (previous_write, discard_unrecorded) = if rebuild {
            match self.owned_export_slot(data, None, include_memories, Some(profile), now)? {
                OwnedExportSlot::Inactive => (None, false),
                OwnedExportSlot::RebuildRequired(_) | OwnedExportSlot::Unrecorded(_, _) => {
                    (None, true)
                }
                OwnedExportSlot::Current(write) => (Some(*write), false),
            }
        } else {
            (None, false)
        };
        let (pending, confirmation) = match if rebuild {
            RetainedExport::None
        } else {
            self.inspect_retained_export(data, profile, &dirty, include_memories, recovering, now)?
        } {
            RetainedExport::None => (None, None),
            RetainedExport::Pending(write) => (Some(write), None),
            RetainedExport::Confirm(proof, owner) => (None, Some((proof, owner))),
            RetainedExport::Replay(write, head) => {
                if memories.is_some() {
                    return Err(finish_task_only_export(&head.profile, data));
                }
                write.replay(data)?;
                return Ok(FolderExportReceipt {
                    route: "unchanged",
                    notes_included: head.profile.include_notes,
                    inventory_root: head.inventory_root,
                    task_count: head.task_count,
                    export_basis: None,
                    written: 0,
                    removed: 0,
                    superseded: Vec::new(),
                    omissions: NoteOmissions::default(),
                    activity_omissions: NoteOmissions::default(),
                    task_bytes: head.task_bytes,
                });
            }
        };
        if recovery_basis_matches == Some(false) {
            if let Some((write, _, _)) = &previous_write
                && !same_parent(data, write)
            {
                return Err(write.restore_combined_export(data));
            }
            return Err(TaskSyncRefusal::MemoryExportBasisChanged
                .invalid("recovery basis differs from committed data HEAD: supply the pre-export folder retained from data HEAD with --memory-recovery-basis, or restore the data branch to the matching commit before retrying")
                .into());
        }
        let proof = confirmation.as_ref().map(|(proof, _)| proof);
        let (plan, memory_bytes, memory_files, clear_capability_staging, publish_memories) =
            if let Some(memories) = memories {
                let (mut plan, mut captured) = self
                    .read_store_at(now)?
                    .plan_task_sync_folder_export_with_memory_confirmation(
                        &self.project_id,
                        profile,
                        rebuild,
                        memories.selected,
                        memories.resolutions,
                        proof,
                        FolderExportTarget::Checkout(custom_branch_name(data)),
                    )?;
                return_named_removals(&mut plan, data, &self.project_id)?;
                withhold_targets_held_out(
                    &plan,
                    data,
                    &self.project_id,
                    memories.selected,
                    &mut captured,
                )?;
                if !plan.complete
                    && !plan
                        .head
                        .as_ref()
                        .is_some_and(|(_, head)| head.rebuild_needs_complete_import())
                    && let Some(write) = pending.as_ref()
                    && !same_parent(data, write)
                    && !recovering
                    && let Some(first_dirty) = dirty.iter().next()
                {
                    return Err(dirty_pending_confirmation_refusal(first_dirty));
                }
                let admitted = (memories.admit)(captured)?;
                (
                    plan,
                    Some(admitted.bytes),
                    admitted.files,
                    admitted.clear_capability_staging,
                    Some(admitted.publish),
                )
            } else {
                let mut plan = self
                    .read_store_at(now)?
                    .plan_task_sync_folder_export_with_confirmation(
                        &self.project_id,
                        profile,
                        rebuild,
                        proof,
                        FolderExportTarget::Checkout(custom_branch_name(data)),
                    )?;
                return_named_removals(&mut plan, data, &self.project_id)?;
                (plan, None, BTreeMap::new(), None, None)
            };
        let (planned, parent_paths) = if plan.complete {
            let (route, mut files, tree, task_bytes) = self.complete(&plan, data, rebuild)?;
            if memory_bytes.is_some()
                && !recovering
                && dirty
                    .iter()
                    .any(|path| path.starts_with(".engram/memories/"))
            {
                return Err(TaskSyncRefusal::MemoryExportComponentChanged
                    .invalid(
                        "memory_export_component_changed: on-disk memory tree has uncommitted edits differing from committed data HEAD. Preserve any loose memory edits, then restore the committed memory component and retry export.",
                    )
                    .into());
            }
            if rebuild {
                let kept = tree
                    .tasks
                    .iter()
                    .map(|task| task.id)
                    .collect::<BTreeSet<_>>();
                for relative in dirty
                    .iter()
                    .filter_map(|path| path.strip_prefix(".engram/"))
                {
                    if !relative.starts_with("tasks/") || files.contains_key(relative) {
                        continue;
                    }
                    let id = task_id(relative)?;
                    if kept.contains(&id) {
                        return Err(changed_folder(
                            "a held task has an uncommitted edit: restore or commit that task's shared file before rebuilding",
                        ));
                    }
                    // The path was already absent on disk. The retained proof
                    // must still account for its removal from the Git parent.
                    files.insert(relative.to_owned(), None);
                }
            }
            // Every path the complete folder writes or removes, and its
            // envelope, as they are before the folder is admitted: a change
            // after this, even one the admission below reads, is never
            // overwritten.
            let folder = data.checkout.join(".engram");
            let mut read = Preimages::new();
            for relative in files
                .keys()
                .map(String::as_str)
                .chain(std::iter::once("project.json"))
            {
                read.insert(relative.to_owned(), fingerprint_path(&folder, relative)?);
            }
            if plan.head.is_none() && !rebuild {
                if dirty
                    .iter()
                    .filter_map(|path| path.strip_prefix(".engram/"))
                    .any(|path| path.starts_with("tasks/") && !files.contains_key(path))
                {
                    let export_flags =
                        export_profile_flags(profile, memory_bytes.is_some(), Some(data));
                    return Err(changed_folder(&format!(
                        "the data folder has an uncommitted task deletion: restore or commit it and import the folder, or run `engram task-sync export DIRECTORY --rebuild{export_flags}` to replace it"
                    )));
                }
                require_unoccupied(data, profile, &tree, memory_bytes.is_some())?;
            }
            let (root, count) = folder_root(&tree.tasks)?;
            let from = plan
                .head
                .as_ref()
                .map(|(_, head)| self.read_store_at(now)?.task_sync_folder_import_basis(head))
                .transpose()?
                .flatten()
                .filter(|from| data.head_commit() == Some(from.commit.as_str()));
            let disk = from
                .map(|from| written_disk(from, &files))
                .transpose()?
                .unwrap_or(FolderDisk::Unbound);
            (
                Planned {
                    route,
                    files,
                    root,
                    count,
                    task_bytes,
                    complete: Some(tree),
                    disk,
                    read,
                },
                None,
            )
        } else {
            let (_, head) = plan
                .head
                .as_ref()
                .context("incremental plan without a head")?;
            let base = export_base(
                head,
                profile,
                data,
                &dirty,
                pending.as_ref(),
                memory_bytes.is_some().then_some(&memory_files),
                recovering,
            )?;
            let memory_only = plan.changes.is_empty() && memory_bytes.is_some();
            let enable_memories =
                memory_only && !directory::read_folder_basis(&envelope)?.memory_capable;
            let memory_write = enable_memories || !memory_files.is_empty();
            if plan.changes.is_empty()
                && (!memory_write
                    || pending.as_ref().is_some_and(|write| {
                        write.memory_files == memory_files && !enable_memories
                    }))
            {
                // An empty plan does not write task files or an envelope.
                if let Some(memory_bytes) = memory_bytes {
                    directory::admit_memories_beside(
                        &data.checkout.join(".engram"),
                        head.task_bytes,
                        memory_bytes,
                    )?;
                }
                self.finish_unchanged_export(
                    data,
                    confirmation.as_ref(),
                    memory_bytes.is_some(),
                    now,
                    || {
                        if let Some(clear) = clear_capability_staging {
                            clear()?;
                        }
                        if let Some(publish) = publish_memories {
                            publish(head.task_bytes)?;
                        }
                        Ok(())
                    },
                )?;
                return Ok(FolderExportReceipt {
                    route: "unchanged",
                    notes_included: plan.project.notes_included,
                    inventory_root: head.inventory_root,
                    task_count: head.task_count,
                    export_basis: None,
                    written: 0,
                    removed: 0,
                    superseded: Vec::new(),
                    omissions: plan.omissions,
                    activity_omissions: plan.activity_omissions,
                    task_bytes: head.task_bytes,
                });
            }
            if pending.is_some() {
                if recovering {
                    return Err(rebuild_combined_export());
                }
                return Err(commit_export_first(profile, memory_bytes.is_some(), data));
            }
            if base.is_none() {
                if recovering {
                    return Err(rebuild_combined_export());
                }
                return Err(changed_folder(
                    "the last export has no retained commit proof: commit its files and import the committed folder, or export with --rebuild",
                ));
            }
            let parent_paths = ExportParentPaths::read(
                &data.checkout,
                &self.project_id,
                data.head_commit(),
                plan.changes
                    .keys()
                    .copied()
                    .map(path)
                    .chain(std::iter::once("project.json".into()))
                    .chain(memory_files.keys().cloned())
                    .collect(),
                GIT_DEADLINE,
            )?;
            let (files, root, count, task_bytes, read) =
                incremental(&plan, head, data, &parent_paths)?;
            // Held tasks keep the other host's documents beside this host's
            // changes; together they must still form a valid folder.
            if !head.pending.is_empty() && !files.is_empty() {
                self.validate_beside_held(
                    head,
                    profile,
                    data,
                    &files,
                    memory_bytes.is_some(),
                    now,
                )?;
            }
            let disk = base
                .map(|from| written_disk(from, &files))
                .transpose()?
                .unwrap_or(FolderDisk::Unbound);
            (
                Planned {
                    route: if memory_only {
                        "unchanged"
                    } else {
                        "incremental"
                    },
                    files,
                    root,
                    count,
                    task_bytes,
                    complete: None,
                    disk,
                    read,
                },
                Some(parent_paths),
            )
        };
        let Planned {
            route,
            mut files,
            root,
            count,
            task_bytes,
            complete,
            disk,
            read,
        } = planned;
        #[cfg(test)]
        if let Some(hook) = AFTER_EXPORT_PLAN.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        let previous = plan.head.as_ref();
        let next = FolderHead {
            project_id: self.project_id.clone(),
            profile: profile.clone(),
            previous: previous.map(|(id, _)| id.clone()),
            reason: match route {
                "bootstrap" => FolderHeadReason::Bootstrap,
                "rebuild" => FolderHeadReason::Rebuild,
                _ => FolderHeadReason::Export,
            },
            cut: plan.cut.clone(),
            decision_position: plan.decision_position,
            inventory_root: root,
            task_count: count,
            task_bytes,
            source: previous.and_then(|(_, head)| head.source.clone()),
            disk,
            // A rebuild wrote this host's version of every conflicted held
            // task, so those are no longer held.
            pending: previous.map_or_else(BTreeMap::new, |(_, head)| {
                head.pending
                    .iter()
                    .filter(|(id, _)| !plan.conflicted.contains(id))
                    .map(|(id, fingerprint)| (*id, fingerprint.clone()))
                    .collect()
            }),
            // Every change the plan saw, passed over by an import or not, is
            // in this export, except a held task's: its held bytes stay, so
            // what changed here stays owed until the hold resolves.
            unexported: plan.held_owed.clone(),
            // A complete export marks the folder rewritten until an import;
            // incremental exports since keep that mark.
            rewritten: complete.is_some() || previous.is_some_and(|(_, head)| head.rewritten),
            exported: if complete.is_some() {
                // A complete folder is bound to no commit; the next import
                // does not read its tasks again, but reads the complete folder.
                BTreeMap::new()
            } else {
                let mut exported =
                    previous.map_or_else(BTreeMap::new, |(_, head)| head.exported.clone());
                for (relative, bytes) in &files {
                    exported.insert(
                        task_id(relative)?,
                        bytes.as_deref().map(|bytes| fingerprint(bytes.as_bytes())),
                    );
                }
                exported
            },
        };
        let basis = IncrementalBasis {
            format: INCREMENTAL_FORMAT.into(),
            inventory_root: root,
            task_count: count,
            cut: plan.cut.clone(),
        };
        // A complete folder also carries its ordered fingerprint, the basis of
        // a complete import; an incremental one never reads every task for it.
        let (envelope, export_basis) = match &complete {
            Some(tree) => {
                let (bytes, fingerprint) =
                    directory::complete_envelope(tree, profile, basis, memory_bytes.is_some())?;
                (Some(bytes), Some(fingerprint))
            }
            None if route == "unchanged" => {
                let envelope = data.checkout.join(".engram/project.json");
                (directory::memory_capability_bytes(&envelope)?, None)
            }
            None => (
                Some(directory::incremental_envelope(
                    &plan.project,
                    profile,
                    basis,
                    memory_bytes.is_some(),
                )?),
                None,
            ),
        };
        if let Some(envelope) = envelope {
            files.insert("project.json".into(), Some(String::from_utf8(envelope)?));
        } else if let Some(memory_bytes) = memory_bytes {
            directory::admit_memories_beside(
                &data.checkout.join(".engram"),
                task_bytes,
                memory_bytes,
            )?;
        }
        // What the readers could not take back is never written.
        let folder = data.checkout.join(".engram");
        let mut policy_bytes = 0_u64;
        for name in [".gitignore", ".gitattributes"] {
            if let Ok(meta) = std::fs::symlink_metadata(folder.join(name)) {
                policy_bytes = policy_bytes.saturating_add(meta.len());
            }
        }
        // The memory component shares the folder's size limit with the tasks.
        directory::admit_written(
            &files,
            count,
            task_bytes,
            policy_bytes.saturating_add(memory_bytes.unwrap_or(0)),
        )?;
        // A file an ignore rule would keep out of the commit refuses before
        // the export is recorded, so nothing is left to replay.
        data.refuse_ignored_files(
            files
                .iter()
                .filter(|(_, bytes)| bytes.is_some())
                .map(|(path, _)| path.as_str()),
        )?;
        // A task file planning read must still be as it read it: a change
        // since, such as a merge into the folder, is never overwritten.
        let mut before = BTreeMap::new();
        for relative in files.keys() {
            let bytes = folder_file_bytes(&folder, relative)?;
            if relative == "project.json"
                && let Some(parent_paths) = &parent_paths
            {
                require_parent_preimage(parent_paths, relative, bytes.as_deref())?;
            }
            let current = bytes.as_deref().map(fingerprint);
            if read
                .get(relative)
                .is_some_and(|planned| *planned != current)
            {
                return Err(changed_folder(&format!(
                    "the data folder's {relative} changed after this export was planned; nothing was written. Commit or import that change, then export again"
                )));
            }
            before.insert(relative.clone(), current);
        }
        // A file already holding its bytes is not rewritten, so not counted.
        let written = files
            .iter()
            .filter(|(path, bytes)| {
                path.as_str() != "project.json"
                    && bytes.as_deref().is_some_and(|bytes| {
                        before.get(*path).cloned().flatten() != Some(fingerprint(bytes.as_bytes()))
                    })
            })
            .count();
        let removed = files
            .iter()
            .filter(|(path, bytes)| {
                bytes.is_none() && before.get(*path).is_some_and(Option::is_some)
            })
            .count();
        let owner = self.folder_write_owner()?;
        let mut write = FolderWrite {
            owner: Some(owner.clone()),
            head: serde_json::to_value(&next)?,
            head_id: None,
            files,
            before,
            parent: Some(data.head_commit().map_or(ExportParent::Unborn, |commit| {
                ExportParent::Commit(commit.to_owned())
            })),
            commit_paths: None,
            published: false,
            explicit_rebuild: rebuild,
            memory_files,
        };
        let parent_paths = match parent_paths {
            Some(paths) => paths,
            None => ExportParentPaths::read(
                &data.checkout,
                &self.project_id,
                data.head_commit(),
                write
                    .files
                    .keys()
                    .chain(write.memory_files.keys())
                    .cloned()
                    .collect(),
                GIT_DEADLINE,
            )?,
        };
        let mut commit_paths = BTreeSet::new();
        for (path, bytes) in write.files.iter().chain(&write.memory_files) {
            if !parent_paths.matches(path, bytes.as_deref().map(str::as_bytes))? {
                commit_paths.insert(path.clone());
            }
        }
        let receipt = FolderExportReceipt {
            route: if commit_paths.is_empty() && written == 0 && removed == 0 {
                "unchanged"
            } else {
                route
            },
            notes_included: plan.project.notes_included,
            inventory_root: root,
            task_count: count,
            export_basis,
            written,
            removed,
            superseded: plan.conflicted.iter().copied().collect(),
            omissions: plan.omissions,
            activity_omissions: plan.activity_omissions,
            task_bytes,
        };
        if commit_paths.is_empty() {
            if let Some((write, _, _)) = previous_write.as_ref()
                && !same_parent(data, write)
                && (!write.published || recovering)
            {
                return Err(if recovering {
                    write.restore_combined_export(data)
                } else {
                    write.moved_interrupted_export(data)?
                });
            }
            if !previous.is_some_and(|(_, head)| {
                head.import_basis()
                    .is_some_and(|basis| data.head_commit() == Some(basis.commit.as_str()))
            }) {
                let reason = "the planned files already match HEAD but this store has no admitted basis for it";
                if discard_unrecorded {
                    let recovery = saved_basis_import_command_for(memory_bytes.is_some(), data);
                    return Err(changed_folder(&format!(
                        "{reason}; run `{recovery}` with your saved pre-merge envelope"
                    )));
                }
                return Err(changed_folder(&format!(
                    "{reason}; import the committed folder first"
                )));
            }
            if dirty
                .iter()
                .any(|path| !recovering || !path.starts_with(".engram/memories/"))
            {
                return Err(changed_folder(
                    "the data folder has uncommitted changes: restore or commit those files to the admitted commit before exporting again",
                ));
            }
            self.finish_unchanged_export(
                data,
                confirmation.as_ref(),
                memory_bytes.is_some(),
                now,
                || {
                    if let Some(clear) = clear_capability_staging {
                        clear()?;
                    }
                    if let Some(publish) = publish_memories {
                        publish(task_bytes)?;
                    }
                    Ok(())
                },
            )?;
            if discard_unrecorded {
                FolderWrite::discard(data, Some(&owner))?;
            }
            return Ok(receipt);
        }
        write.commit_paths = Some(commit_paths);
        let previous_bytes = write.retained_bytes(data)?;
        let mut retained = false;
        let recorded = self
            .lock_store_at(now)?
            .record_task_sync_folder_publication(
                Some(next),
                proof,
                memory_bytes.is_some(),
                now,
                |head| {
                    let (id, head) = head.context("new export head missing")?;
                    write.head = serde_json::to_value(head)?;
                    write.head_id = Some(id.clone());
                    data.check_head()?;
                    retained = true;
                    write.retain(data)?;
                    #[cfg(test)]
                    if let Some(hook) = AFTER_EXPORT_RETAIN.with(std::cell::Cell::take) {
                        hook()?;
                    }
                    Ok(())
                },
            );
        if let Err(error) = recorded {
            if retained {
                write
                    .restore_retained(data, previous_bytes.as_deref())
                    .with_context(|| format!("restoring the previous proof after {error:#}"))?;
            }
            return Err(error);
        }
        if let Some(clear) = clear_capability_staging {
            data.check_head()?;
            clear()?;
        }
        write.publish_with_memories(data, || match publish_memories {
            Some(publish) => publish(task_bytes),
            None => Ok(()),
        })?;
        Ok(receipt)
    }

    pub(super) fn require_task_only_folder(
        &self,
        data: &DataWorktree,
        operation: &str,
        replace_unrecorded: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let envelope = data.checkout.join(".engram").join("project.json");
        if envelope.try_exists()?
            && directory::read_folder_basis(&envelope)
                .with_context(|| format!("reading {}", envelope.display()))?
                .memory_capable
        {
            return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
                .invalid(format!(
                    "the data folder carries the memory component: {operation} with --include-memories"
                ))
                .into());
        }
        directory::require_task_only_head(data, operation)?;
        if let Some((write, _, _)) =
            self.recorded_export(data, replace_unrecorded, false, None, now)?
            && write.writes_memories()?
        {
            return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
                    .invalid(format!(
                        "the retained export carries the memory component: {operation} with --include-memories"
                    ))
                    .into());
        }
        Ok(())
    }

    /// Verify the retained write against the one commit immediately after its
    /// observed parent. No body of a Git task blob enters this path.
    fn inspect_retained_export(
        &self,
        data: &DataWorktree,
        profile: &ExportProfile,
        dirty: &BTreeSet<String>,
        include_memories: bool,
        recovering: bool,
        now: DateTime<Utc>,
    ) -> Result<RetainedExport> {
        let Some((write, id, head)) =
            self.recorded_export(data, false, include_memories, Some(profile), now)?
        else {
            return Ok(RetainedExport::None);
        };
        if recovering {
            return Err(if same_parent(data, &write) {
                if !write.published && !write.writes_memories()? {
                    finish_task_only_export(&head.profile, data)
                } else {
                    rebuild_combined_export()
                }
            } else {
                write.restore_combined_export(data)
            });
        }
        if !write.published {
            if !same_parent(data, &write) {
                return Err(write.moved_interrupted_export(data)?);
            }
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            return Ok(RetainedExport::Replay(write, head));
        }
        if head.reason == FolderHeadReason::Rebuild && !head.pending.is_empty() {
            return Err(held_rebuild_basis_required(
                write.writes_memories()?,
                custom_branch_name(data),
            ));
        }
        if !head.rebuild_needs_complete_import() && same_parent(data, &write) {
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            if dirty.is_empty() && data.head_commit().is_some() {
                let recovery = saved_basis_import_command_for(false, data);
                return Err(changed_folder(&format!(
                    "the data folder is clean at the export's original commit; restore and commit the exact export, or run `{recovery}` with the saved envelope"
                )));
            }
            return Err(commit_export_first(profile, include_memories, data));
        }
        if !head.rebuild_needs_complete_import()
            && head.profile.include_notes == profile.include_notes
            && let Some(proof) = self.prove_export_commit(data, dirty, &write, &id, &head, false)?
        {
            return Ok(RetainedExport::Confirm(proof, write.owner));
        }
        Ok(RetainedExport::Pending(write))
    }

    fn prove_written_commit(
        &self,
        data: &DataWorktree,
        dirty: &BTreeSet<String>,
        write: &FolderWrite,
        head: &FolderHead,
        allow_descendant: bool,
    ) -> Result<Option<String>> {
        let (Some(tip), Some(parent), Some(paths)) = (
            data.head_commit().filter(|_| dirty.is_empty()),
            &write.parent,
            &write.commit_paths,
        ) else {
            return Ok(None);
        };
        let parent = match parent {
            ExportParent::Unborn => None,
            ExportParent::Commit(commit) => Some(commit.as_str()),
        };
        let candidates = if allow_descendant {
            commits_after_parent(&data.checkout, tip, parent)?
        } else {
            vec![tip.to_owned()]
        };
        if candidates.is_empty() {
            return Ok(None);
        }
        let postimages = write
            .files
            .iter()
            .chain(&write.memory_files)
            .filter(|(path, _)| paths.contains(*path))
            .map(|(path, bytes)| (path.as_str(), bytes.as_deref()))
            .collect::<BTreeMap<_, _>>();
        if postimages.len() != paths.len() {
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            let export_flags = export_profile_flags(&head.profile, false, Some(data));
            return Err(changed_folder(&format!(
                "the retained export proof is incomplete; run `engram task-sync export DIRECTORY --rebuild{export_flags}`"
            )));
        }
        let mut matched = Vec::new();
        for candidate in &candidates {
            if task_sync::git::matches_export_commit(
                &data.checkout,
                &self.project_id,
                parent,
                candidate,
                &postimages,
                GIT_DEADLINE,
            )? {
                matched.push(candidate.as_str());
                if matched.len() > 1 {
                    return Ok(None);
                }
            }
        }
        let [commit] = matched.as_slice() else {
            return Ok(None);
        };
        let commit = *commit;
        // The proven commit becomes the comparison basis: like every data
        // commit it holds only `.engram/` at its root, inherited entries too.
        data.check_root_tree(commit)?;
        Ok(Some(commit.to_owned()))
    }

    fn prove_export_commit(
        &self,
        data: &DataWorktree,
        dirty: &BTreeSet<String>,
        write: &FolderWrite,
        id: &ObjectId,
        head: &FolderHead,
        allow_descendant: bool,
    ) -> Result<Option<FolderExportConfirmation>> {
        let Some(commit) = self.prove_written_commit(data, dirty, write, head, allow_descendant)?
        else {
            return Ok(None);
        };
        let documents = write
            .files
            .iter()
            .filter(|(path, _)| path.as_str() != "project.json")
            .map(|(path, bytes)| {
                let id = task_id(path)?;
                let document = bytes
                    .as_deref()
                    .map(|bytes| task_sync::parse::<TaskDocument>(bytes.as_bytes()))
                    .transpose()?;
                anyhow::ensure!(
                    document.as_ref().is_none_or(|document| document.id == id),
                    "retained task file differs from its id"
                );
                Ok((id, document))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        // A complete write can inherit policy files outside its exact diff
        // and can retain task files whose checkout lengths differ from Git.
        // Admit its committed modes and sizes before binding the basis.
        let task_bytes = if matches!(
            head.reason,
            FolderHeadReason::Bootstrap | FolderHeadReason::Rebuild
        ) {
            let (paths, bytes, _) = data.committed_task_files(&commit)?;
            let count = paths
                .iter()
                .filter(|path| path.starts_with(".engram/tasks/"))
                .count();
            if u64::try_from(count)? != head.task_count {
                let recovery = saved_basis_import_command_for(write.writes_memories()?, data);
                return Err(changed_folder(&format!(
                    "the complete export commit differs from the recorded task inventory; preserve the planning you want to keep and run `{recovery}` with your saved envelope"
                )));
            }
            bytes
        } else {
            head.task_bytes
        };
        data.check_head()?;
        Ok(Some(FolderExportConfirmation {
            expected: id.clone(),
            head: head.clone(),
            commit,
            task_bytes,
            changes: documents,
            explicit_rebuild: write.explicit_rebuild || head.reason == FolderHeadReason::Rebuild,
        }))
    }

    /// Prove an owned pending legacy `FolderWrite` journal directly against a
    /// pinned settled commit on `sync_ref` (without requiring `data.head_commit()`
    /// to still equal `candidate`, so a clean Git-only successor on the attached
    /// legacy branch does not block post-CAS SQLite rollback recovery).
    pub(super) fn prove_settled_legacy_export_commit(
        &self,
        repo: &Path,
        candidate: &str,
        data: &DataWorktree,
        include_notes: bool,
        expected_head_id: &ObjectId,
        now: DateTime<Utc>,
    ) -> Result<Option<FolderExportConfirmation>> {
        let (write, id, head) =
            match self.owned_export_slot(data, Some(include_notes), false, None, now)? {
                OwnedExportSlot::Current(write) => *write,
                OwnedExportSlot::Inactive => return Ok(None),
                OwnedExportSlot::RebuildRequired(error) | OwnedExportSlot::Unrecorded(error, _) => {
                    return Err(error);
                }
            };
        if &id != expected_head_id || !write.published || head.rebuild_needs_complete_import() {
            return Ok(None);
        }
        let (Some(parent), Some(paths)) = (&write.parent, &write.commit_paths) else {
            return Ok(None);
        };
        let parent = match parent {
            ExportParent::Unborn => None,
            ExportParent::Commit(commit) => Some(commit.as_str()),
        };
        let postimages = write
            .files
            .iter()
            .chain(&write.memory_files)
            .filter(|(path, _)| paths.contains(*path))
            .map(|(path, bytes)| (path.as_str(), bytes.as_deref()))
            .collect::<BTreeMap<_, _>>();
        if postimages.len() != paths.len() {
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            let export_flags = export_profile_flags(&head.profile, false, Some(data));
            return Err(changed_folder(&format!(
                "the retained export proof is incomplete; run `engram task-sync export DIRECTORY --rebuild{export_flags}`"
            )));
        }
        if !task_sync::git::matches_export_commit(
            repo,
            &self.project_id,
            parent,
            candidate,
            &postimages,
            GIT_DEADLINE,
        )? {
            return Ok(None);
        }
        data.check_root_tree(candidate)?;
        let documents = write
            .files
            .iter()
            .filter(|(path, _)| path.as_str() != "project.json")
            .map(|(path, bytes)| {
                let id = task_id(path)?;
                let document = bytes
                    .as_deref()
                    .map(|bytes| task_sync::parse::<TaskDocument>(bytes.as_bytes()))
                    .transpose()?;
                anyhow::ensure!(
                    document.as_ref().is_none_or(|document| document.id == id),
                    "retained task file differs from its id"
                );
                Ok((id, document))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let task_bytes = if matches!(
            head.reason,
            FolderHeadReason::Bootstrap | FolderHeadReason::Rebuild
        ) {
            let (paths, bytes, _) =
                task_sync::data_worktree::committed_task_files_in(repo, candidate)?;
            let count = paths
                .iter()
                .filter(|path| path.starts_with(".engram/tasks/"))
                .count();
            if u64::try_from(count)? != head.task_count {
                let recovery = saved_basis_import_command_for(write.writes_memories()?, data);
                return Err(changed_folder(&format!(
                    "the complete export commit differs from the recorded task inventory; preserve the planning you want to keep and run `{recovery}` with your saved envelope"
                )));
            }
            bytes
        } else {
            head.task_bytes
        };
        let explicit_rebuild = write.explicit_rebuild || head.reason == FolderHeadReason::Rebuild;
        Ok(Some(FolderExportConfirmation {
            expected: id,
            head,
            commit: candidate.to_owned(),
            task_bytes,
            changes: documents,
            explicit_rebuild,
        }))
    }

    /// Inspect a retained write without replaying or adopting it. An ordinary
    /// import can apply the exact proof with its other database changes.
    #[allow(
        clippy::too_many_arguments,
        reason = "folder import recovery depends on basis, note/memory components, rebuild, dry-run, and clock"
    )]
    pub(super) fn prepare_folder_import(
        &self,
        data: &DataWorktree,
        basis: Option<&directory::DestinationBasis>,
        include_notes: bool,
        scope: FolderImportScope,
        rebuild: bool,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<FolderImportRecovery> {
        let include_memories = scope == FolderImportScope::TasksAndMemories;
        let saved_basis = matches!(basis, Some(directory::DestinationBasis::Recorded(_)));
        let complete_recovery =
            |owner, replacement_profile, committed_basis| FolderImportRecovery {
                confirmation: None,
                owner: if dry_run { None } else { owner },
                committed_basis: Some(committed_basis),
                replacement_profile,
                uncertain_notes: BTreeMap::new(),
                retained_comparison: None,
                retained_rebuild_head: None,
            };
        let (write, id, head) = match self.owned_export_slot(
            data,
            Some(include_notes),
            include_memories,
            None,
            now,
        )? {
            OwnedExportSlot::Inactive => return Ok(FolderImportRecovery::default()),
            OwnedExportSlot::RebuildRequired(_) if matches!(basis, Some(directory::DestinationBasis::Recorded(recorded)) if recorded.profile.include_notes) =>
            {
                return Err(changed_folder(
                    "the retained export journal is unreadable, so shared note removals cannot be verified; restore the journal or reconcile the notes with the source before retrying",
                ));
            }
            OwnedExportSlot::Unrecorded(_, Some(write)) if saved_basis => {
                let store = self.read_store_at(now)?;
                if store.with_task_sync_note_admission_cache(&self.project_id, |was_admitted| {
                    unconfirmed_note_removal(data, &write, |work, note| {
                        Ok(was_admitted(work, note)?)
                    })
                })? {
                    return Err(changed_folder(
                        "cannot verify whether removed notes were published by this host; restore the retained export commit or reconcile the notes with the source before retrying",
                    ));
                }
                let mut recovery =
                    complete_recovery(write.owner.clone(), None, RecoveryBasis::MatchingCheckout);
                recovery.retained_comparison =
                    self.retained_export_comparison(data, &write, basis)?;
                recovery.uncertain_notes = self.unconfirmed_native_notes(&write, now)?;
                return Ok(recovery);
            }
            OwnedExportSlot::RebuildRequired(_) if saved_basis => {
                // A saved task basis can support task-only import, but an
                // undecodable journal cannot prove it had no memory component.
                // A combined saved-basis import (`TasksAndMemories`) reconciles
                // both components and may clear this host's own malformed slot.
                let owner = match scope {
                    FolderImportScope::TasksAndMemories => Some(self.folder_write_owner()?),
                    FolderImportScope::TasksOnly => None,
                };
                return Ok(complete_recovery(
                    owner,
                    None,
                    RecoveryBasis::MatchingCheckout,
                ));
            }
            OwnedExportSlot::RebuildRequired(error) | OwnedExportSlot::Unrecorded(error, _) => {
                return Err(error);
            }
            OwnedExportSlot::Current(write) => *write,
        };
        if !write.published {
            if !same_parent(data, &write) {
                if saved_basis && write.parent == Some(ExportParent::Unborn) {
                    // An explicit basis may reconcile the committed folder
                    // without replaying or adopting the interrupted write.
                    let dirty = data.folder_changes_admitted(true)?;
                    if let Some(proof) = optional_git_witness(
                        self.prove_export_commit(data, &dirty, &write, &id, &head, true),
                    )? {
                        return Ok(FolderImportRecovery {
                            confirmation: Some(proof),
                            owner: if dry_run { None } else { write.owner },
                            committed_basis: Some(RecoveryBasis::MatchingCheckout),
                            replacement_profile: Some(head.profile.include_notes),
                            uncertain_notes: BTreeMap::new(),
                            retained_comparison: None,
                            retained_rebuild_head: None,
                        });
                    }
                    if {
                        let store = self.read_store_at(now)?;
                        store.with_task_sync_note_admission_cache(
                            &self.project_id,
                            |was_admitted| {
                                unconfirmed_note_removal(data, &write, |work, note| {
                                    Ok(was_admitted(work, note)?)
                                })
                            },
                        )?
                    } {
                        return Err(changed_folder(
                            "cannot verify whether removed notes were published by this host; restore the retained export commit or reconcile the notes with the source before retrying",
                        ));
                    }
                    let mut recovery = complete_recovery(
                        write.owner.clone(),
                        Some(head.profile.include_notes),
                        RecoveryBasis::MatchingCheckout,
                    );
                    recovery.retained_comparison =
                        self.retained_export_comparison(data, &write, basis)?;
                    recovery.uncertain_notes = self.unconfirmed_native_notes(&write, now)?;
                    return Ok(recovery);
                }
                return Err(write.moved_interrupted_export(data)?);
            }
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            write.validate_replay(data)?;
            return Err(interrupted_rebuild_commit_required(&head.profile, data));
        }
        if basis.is_none() && head.rebuild_needs_complete_import() {
            return Err(unbound_rebuild_basis_required(
                write.writes_memories()?,
                custom_branch_name(data),
            ));
        }
        if head.reason == FolderHeadReason::Rebuild && !head.pending.is_empty() {
            if rebuild && saved_basis {
                if {
                    let store = self.read_store_at(now)?;
                    store.with_task_sync_note_admission_cache(&self.project_id, |was_admitted| {
                        unconfirmed_note_removal(data, &write, |work, note| {
                            Ok(was_admitted(work, note)?)
                        })
                    })?
                } {
                    return Err(changed_folder(
                        "cannot verify whether removed notes were published by this host; restore the retained export commit or reconcile the notes with the source before retrying",
                    ));
                }
                let mut recovery = complete_recovery(
                    write.owner.clone(),
                    Some(head.profile.include_notes),
                    RecoveryBasis::Committed,
                );
                recovery.retained_comparison =
                    self.retained_export_comparison(data, &write, basis)?;
                let dirty = data.folder_changes_admitted(true)?;
                if let Some(rebuild_commit) = optional_git_witness(
                    self.prove_written_commit(data, &dirty, &write, &head, true),
                )? {
                    data.check_head()?;
                    recovery.retained_rebuild_head = Some((id, head.clone(), rebuild_commit));
                }
                recovery.uncertain_notes = self.unconfirmed_native_notes(&write, now)?;
                return Ok(recovery);
            }
            if basis.is_none() && !rebuild {
                return Err(held_rebuild_basis_required(
                    include_memories,
                    custom_branch_name(data),
                ));
            }
        }
        if basis.is_none() && !rebuild {
            let dirty = data.folder_changes_admitted(true)?;
            if let Some(proof) =
                self.prove_export_commit(data, &dirty, &write, &id, &head, false)?
            {
                return Ok(FolderImportRecovery {
                    confirmation: Some(proof),
                    owner: if dry_run { None } else { write.owner },
                    committed_basis: None,
                    replacement_profile: None,
                    uncertain_notes: BTreeMap::new(),
                    retained_comparison: None,
                    retained_rebuild_head: None,
                });
            }
            let saved_basis = saved_basis_import_command_for(include_memories, data);
            let recovery = if same_parent(data, &write) {
                format!(
                    "restore the exact exported files and commit them at their original parent, then retry import before fetching or merging. If that is not possible, commit the planning you want to keep and run `{saved_basis}`"
                )
            } else {
                format!(
                    "preserve the data branch and include any local edits you want to keep in the merged commit. Then run `{saved_basis}` using your saved envelope"
                )
            };
            return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid(format!("cannot confirm the exact export: {recovery}"))
                .into());
        }
        {
            let dirty = data.folder_changes_admitted(true)?;
            if let Some(proof) = optional_git_witness(
                self.prove_export_commit(data, &dirty, &write, &id, &head, true),
            )? {
                return Ok(FolderImportRecovery {
                    confirmation: Some(proof),
                    owner: if dry_run { None } else { write.owner },
                    committed_basis: None,
                    replacement_profile: None,
                    uncertain_notes: BTreeMap::new(),
                    retained_comparison: None,
                    retained_rebuild_head: None,
                });
            }
        }
        if {
            let store = self.read_store_at(now)?;
            store.with_task_sync_note_admission_cache(&self.project_id, |was_admitted| {
                unconfirmed_note_removal(data, &write, |work, note| Ok(was_admitted(work, note)?))
            })?
        } {
            return Err(changed_folder(
                "cannot verify whether removed notes were published by this host; restore the retained export commit or reconcile the notes with the source before retrying",
            ));
        }
        let uncertain_notes = self.unconfirmed_native_notes(&write, now)?;
        let retained_comparison = self.retained_export_comparison(data, &write, basis)?;
        Ok(FolderImportRecovery {
            confirmation: None,
            uncertain_notes,
            retained_comparison,
            retained_rebuild_head: None,
            owner: None,
            committed_basis: None,
            replacement_profile: None,
        })
    }

    fn finish_unchanged_export(
        &self,
        data: &DataWorktree,
        confirmation: Option<&(FolderExportConfirmation, Option<ObjectId>)>,
        include_memories: bool,
        now: DateTime<Utc>,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let publish_checked = || {
            data.check_head()?;
            publish()
        };
        if let Some((proof, owner)) = confirmation {
            self.lock_store_at(now)?
                .record_task_sync_folder_publication(
                    None,
                    Some(proof),
                    include_memories,
                    now,
                    |_| publish_checked(),
                )?;
            FolderWrite::discard(data, owner.as_ref())
        } else {
            publish_checked()
        }
    }

    pub(super) fn folder_write_owner(&self) -> Result<ObjectId> {
        let database = self.database.canonicalize()?;
        let store = crate::diagnostics::Fingerprint::store(&database);
        // A host-private filename fingerprint. Moving the database requires
        // import to establish a new comparison basis at its new path.
        let filename_key = serde_json::to_vec(&(store, &self.project_id))?;
        Ok(ObjectId::from_canonical_bytes(&filename_key))
    }

    fn unconfirmed_native_notes(
        &self,
        write: &FolderWrite,
        now: DateTime<Utc>,
    ) -> Result<BTreeMap<WorkId, BTreeSet<ObjectId>>> {
        let store = self.read_store_at(now)?;
        let mut uncertain = BTreeMap::<WorkId, BTreeSet<ObjectId>>::new();
        for (relative, bytes) in &write.files {
            if !relative.starts_with("tasks/") {
                continue;
            }
            let Some(bytes) = bytes else { continue };
            let id = task_id(relative)?;
            let document: TaskDocument = task_sync::parse(bytes.as_bytes())?;
            anyhow::ensure!(document.id == id, "retained task file differs from its id");
            let note_ids: BTreeSet<ObjectId> =
                document.notes.into_iter().map(|note| note.id).collect();
            let decision_ids: BTreeSet<ObjectId> = document
                .decisions
                .into_iter()
                .map(|decision| decision.id)
                .collect();
            let unadmitted_notes =
                store.task_sync_unadmitted_native_notes(&self.project_id, id, &note_ids)?;
            let unadmitted_decisions =
                store.task_sync_unadmitted_native_decisions(&self.project_id, id, &decision_ids)?;
            if !unadmitted_notes.is_empty() || !unadmitted_decisions.is_empty() {
                let entry = uncertain.entry(id).or_default();
                entry.extend(unadmitted_notes);
                entry.extend(unadmitted_decisions);
            }
        }
        Ok(uncertain)
    }

    fn retained_export_comparison(
        &self,
        data: &DataWorktree,
        write: &FolderWrite,
        basis: Option<&directory::DestinationBasis>,
    ) -> Result<Option<TaskTree>> {
        let (Some(directory::DestinationBasis::Recorded(basis)), Some(parent)) =
            (basis, &write.parent)
        else {
            return Ok(None);
        };
        let Some(incremental) = &basis.incremental else {
            return Ok(None);
        };
        let planned: FolderHead = serde_json::from_value(write.head.clone())?;
        if planned.project_id != self.project_id
            || planned.profile != basis.profile
            || planned.inventory_root != incremental.inventory_root
            || planned.task_count != incremental.task_count
            || planned.cut != incremental.cut
        {
            return Ok(None);
        }
        let mut tree = match parent {
            ExportParent::Unborn => TaskTree {
                project: task_sync::ProjectDocument {
                    format: task_sync::FORMAT.into(),
                    project_id: self.project_id.clone(),
                    notes_included: basis.profile.include_notes,
                },
                tasks: Vec::new(),
            },
            ExportParent::Commit(parent) => {
                if !optional_git_witness(
                    retained_parent_available(&data.checkout, parent).map(Some),
                )?
                .unwrap_or(false)
                {
                    return Ok(None);
                }
                let Some(snapshot) = optional_git_witness(
                    task_sync::git::read_task_snapshot_bounded(
                        &data.checkout,
                        &self.project_id,
                        parent,
                        GIT_DEADLINE,
                    )
                    .map(Some),
                )?
                else {
                    return Ok(None);
                };
                snapshot.tree
            }
        };
        tree.project.notes_included = basis.profile.include_notes;
        let mut tasks = tree
            .tasks
            .into_iter()
            .map(|task| (task.id, task))
            .collect::<BTreeMap<_, _>>();
        for (path, bytes) in &write.files {
            if !path.starts_with("tasks/") {
                continue;
            }
            let id = task_id(path)?;
            if let Some(bytes) = bytes {
                let task: TaskDocument = task_sync::parse(bytes.as_bytes())?;
                anyhow::ensure!(task.id == id, "retained task file differs from its id");
                tasks.insert(id, task);
            } else {
                tasks.remove(&id);
            }
        }
        tree.tasks = tasks.into_values().collect();
        let root = tree
            .tasks
            .iter()
            .try_fold(InventoryRoot::ZERO, InventoryRoot::including)?;
        if root != incremental.inventory_root || tree.tasks.len() as u64 != incremental.task_count {
            return Ok(None);
        }
        Ok(Some(tree))
    }

    fn recorded_export(
        &self,
        data: &DataWorktree,
        replace_unrecorded: bool,
        include_memories: bool,
        export_profile: Option<&ExportProfile>,
        now: DateTime<Utc>,
    ) -> Result<Option<(FolderWrite, ObjectId, FolderHead)>> {
        match self.owned_export_slot(data, None, include_memories, export_profile, now)? {
            OwnedExportSlot::Inactive => Ok(None),
            OwnedExportSlot::RebuildRequired(_) | OwnedExportSlot::Unrecorded(_, _)
                if replace_unrecorded =>
            {
                Ok(None)
            }
            OwnedExportSlot::RebuildRequired(error) | OwnedExportSlot::Unrecorded(error, _) => {
                Err(error)
            }
            OwnedExportSlot::Current(write) => Ok(Some(*write)),
        }
    }

    fn owned_export_slot(
        &self,
        data: &DataWorktree,
        import_notes: Option<bool>,
        include_memories: bool,
        export_profile: Option<&ExportProfile>,
        now: DateTime<Utc>,
    ) -> Result<OwnedExportSlot> {
        let owner = self.folder_write_owner()?;
        let Some(mut journal) = FolderWrite::open(data, Some(&owner))? else {
            return Ok(OwnedExportSlot::Inactive);
        };
        let journal_path = journal.path().to_path_buf();
        let malformed = || {
            let malformed_memories = include_memories
                || directory::read_folder_basis(
                    &data.checkout.join(".engram").join("project.json"),
                )
                .is_ok_and(|basis| basis.memory_capable);
            let flags = if let Some(profile) = export_profile {
                export_profile_flags(profile, malformed_memories, Some(data))
            } else {
                task_sync::data_worktree::export_command_flags(
                    malformed_memories,
                    import_notes == Some(true),
                    None,
                    custom_branch_name(data),
                )
            };
            OwnedExportSlot::RebuildRequired(changed_folder(&format!(
                "retained export journal at {} is malformed; preserve the malformed proof and run `engram task-sync export DIRECTORY --rebuild{flags}`",
                journal_path.display()
            )))
        };
        let store = self.read_store_at(now)?;
        if let Some((id, fingerprint)) = journal.head_key()?
            && store.task_sync_folder_head_is_displaced(&self.project_id, &id, &fingerprint)?
        {
            return Ok(OwnedExportSlot::Inactive);
        }
        let write = match journal.read() {
            Err(error) if error.downcast_ref::<serde_json::Error>().is_some() => {
                return Ok(malformed());
            }
            result => result?,
        };
        let planned: FolderHead = match serde_json::from_value(write.head.clone()) {
            Ok(head) => head,
            Err(_) => return Ok(malformed()),
        };
        if planned.project_id != self.project_id {
            return Ok(OwnedExportSlot::Inactive);
        }
        // Only an import of this profile may adjudicate or consume its
        // journal, including one whose publication was interrupted.
        if import_notes.is_some_and(|notes| planned.profile.include_notes != notes) {
            if write.writes_memories()? {
                return Err(rebuild_combined_export());
            }
            return Ok(OwnedExportSlot::Inactive);
        }
        if let Some((id, head)) = store.task_sync_folder_head(&self.project_id, &planned.profile)?
            && head == planned
            && write.head_id.as_ref().is_none_or(|key| *key == id)
        {
            return Ok(OwnedExportSlot::Current(Box::new((write, id, head))));
        }
        // An explicit import may move the head while leaving its earlier
        // proof in the slot. Only a never-recorded head requires recovery.
        if let Some(id) = &write.head_id
            && store.task_sync_folder_head_was_recorded(id, &planned)?
        {
            return Ok(OwnedExportSlot::Inactive);
        }
        let memory = write.writes_memories()?;
        let export_flags = export_profile_flags(&planned.profile, false, Some(data));
        Ok(OwnedExportSlot::Unrecorded(
            if memory {
                rebuild_combined_export()
            } else {
                changed_folder(&format!(
                    "the retained export has no recorded head. Run `engram task-sync export DIRECTORY --rebuild{export_flags}` to replace the interrupted write"
                ))
            },
            (!memory).then(|| Box::new(write)),
        ))
    }

    /// The complete folder: every exported task, removal of every other task
    /// file, and held tasks left with the other host's bytes. A held task
    /// whose planning changed here too gets this host's version instead. A
    /// held task whose file is gone from the folder is restored from the
    /// commit the last import recorded; one absent there too was removed by
    /// that host, and stays out unless a task this rebuild writes names it,
    /// when the plan already counts it conflicted.
    fn complete(
        &self,
        plan: &FolderExportPlan,
        data: &DataWorktree,
        rebuild: bool,
    ) -> Result<(&'static str, Files, TaskTree, u64)> {
        let folder = data.checkout.join(".engram");
        let head = plan.head.as_ref().map(|(_, head)| head);
        let pending = head.map_or_else(BTreeSet::new, |head| {
            head.pending
                .keys()
                .copied()
                .filter(|id| !plan.conflicted.contains(id))
                .collect::<BTreeSet<_>>()
        });
        let mut files = Files::new();
        let mut tasks = Vec::new();
        for (&id, document) in &plan.changes {
            if pending.contains(&id) {
                continue;
            }
            if let Some(document) = document {
                files.insert(
                    path(id),
                    Some(String::from_utf8(task_sync::pretty(document)?)?),
                );
                tasks.push(document.clone());
            }
        }
        let tasks_directory = require_tasks_directory(&folder)?;
        let mut missing = Vec::new();
        // A held task's file stays as the other host wrote it, at its size.
        let mut kept_bytes = 0_u64;
        for &id in &pending {
            if tasks_directory.is_none() {
                missing.push(id);
                continue;
            }
            match on_disk(&folder, id)? {
                Some((incoming, stored)) => {
                    tasks.push(incoming);
                    kept_bytes += stored;
                }
                None => missing.push(id),
            }
        }
        if !missing.is_empty() {
            // The commit the last import read holds every held task's bytes.
            let commit = head
                .and_then(|head| head.source.as_ref())
                .map(|source| source.commit.as_str())
                .ok_or_else(|| {
                    TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                        "the folder lost the file of a task the last import held, and no commit records it; restore the folder or import it again before exporting: {}",
                        missing
                            .iter()
                            .map(|id| id.0.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;
            let restored = task_sync::git::read_tasks_at(
                &data.checkout,
                &self.project_id,
                commit,
                missing,
                GIT_DEADLINE,
            )?;
            for (id, document) in restored {
                if let Some(document) = document {
                    files.insert(
                        path(id),
                        Some(String::from_utf8(task_sync::pretty(&document)?)?),
                    );
                    tasks.push(document);
                }
            }
        }
        // Any other task file left from an earlier folder is removed. Only
        // the canonical name of a task is part of the layout.
        let kept = tasks
            .iter()
            .map(|task| task.id)
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(directory) = tasks_directory {
            for entry in std::fs::read_dir(&directory).with_context(|| {
                format!(
                    "failed to list task directory .engram/tasks at {}; check permissions or restore .engram/tasks from data HEAD and retry export",
                    directory.display()
                )
            })? {
                let raw_name = entry
                    .with_context(|| {
                        format!(
                            "failed to read entry in task directory .engram/tasks at {}; check permissions or restore .engram/tasks from data HEAD and retry export",
                            directory.display()
                        )
                    })?
                    .file_name();
                let Some(name) = raw_name.to_str() else {
                    let display = escape_display_path(&raw_name.to_string_lossy());
                    return Err(TaskSyncRefusal::DestinationNonUtf8Name
                        .invalid(format!(
                            "task file name is not UTF-8 under .engram/tasks ({display}); remove or move the non-UTF-8 entry out of .engram/tasks, commit the removal on the data branch if it is tracked, then retry export"
                        ))
                        .into());
                };
                let id = name
                    .strip_suffix(".json")
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .map(WorkId)
                    .filter(|id| name == format!("{}.json", id.0))
                    .ok_or_else(|| {
                        let display = escape_display_path(name);
                        TaskSyncRefusal::DestinationUnknownEntry.invalid(format!(
                            "the task folder holds an entry the format does not define: .engram/tasks/{display}; remove or move that entry out of .engram/tasks (only canonical `<uuid>.json` task files are allowed), commit the removal on the data branch if it is tracked, then retry export"
                        ))
                    })?;
                if !kept.contains(&id) {
                    files.insert(path(id), None);
                }
            }
        }
        tasks.sort_by_key(|task| task.id.0);
        let route = if plan.head.is_none() && (!rebuild || data.head_commit().is_none()) {
            "bootstrap"
        } else {
            "rebuild"
        };
        let mut task_bytes = kept_bytes;
        for bytes in files.values().flatten() {
            task_bytes += u64::try_from(bytes.len())?;
        }
        Ok((
            route,
            files,
            TaskTree {
                project: plan.project.clone(),
                tasks,
            },
            task_bytes,
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FolderImportScope {
    TasksOnly,
    TasksAndMemories,
}

#[derive(Default)]
pub(super) struct FolderImportRecovery {
    owner: Option<ObjectId>,
    pub(super) confirmation: Option<FolderExportConfirmation>,
    pub(super) committed_basis: Option<RecoveryBasis>,
    pub(super) replacement_profile: Option<bool>,
    pub(super) uncertain_notes: BTreeMap<WorkId, BTreeSet<ObjectId>>,
    pub(super) retained_comparison: Option<TaskTree>,
    pub(super) retained_rebuild_head: Option<(ObjectId, FolderHead, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryBasis {
    /// An interrupted publication requires the checkout to match the commit.
    MatchingCheckout,
    /// A retained held task uses the clean commit's content, including when
    /// checkout conversion materializes a different representation.
    Committed,
}

impl FolderImportRecovery {
    pub(super) fn finish(&self, data: &DataWorktree) -> Result<()> {
        if let Some(owner) = &self.owner {
            FolderWrite::discard(data, Some(owner))?;
        }
        Ok(())
    }
}

fn same_parent(data: &DataWorktree, write: &FolderWrite) -> bool {
    match &write.parent {
        Some(ExportParent::Commit(commit)) => data.head_commit() == Some(commit.as_str()),
        Some(ExportParent::Unborn) => data.head_commit().is_none(),
        None => false,
    }
}

fn custom_branch_name(data: &DataWorktree) -> Option<&str> {
    task_sync::data_worktree::custom_branch_name(&data.reference)
}

fn import_flags(include_memories: bool, data: &DataWorktree) -> String {
    task_sync::data_worktree::import_command_flags(include_memories, custom_branch_name(data))
}

fn saved_basis_import_command_for(include_memories: bool, data: &DataWorktree) -> String {
    task_sync::data_worktree::saved_basis_import_command_for(
        include_memories,
        custom_branch_name(data),
    )
}

fn export_profile_flags(
    profile: &ExportProfile,
    include_memories: bool,
    data: Option<&DataWorktree>,
) -> String {
    task_sync::data_worktree::export_command_flags(
        include_memories,
        profile.include_notes,
        profile.origin_machine.as_deref(),
        data.and_then(custom_branch_name),
    )
}

fn commit_export_first(
    profile: &ExportProfile,
    include_memories: bool,
    data: &DataWorktree,
) -> anyhow::Error {
    let flags = export_profile_flags(profile, include_memories, Some(data));
    changed_folder(&format!(
        "commit the exported folder, then run `engram task-sync export DIRECTORY{flags}` again, or rerun with `--rebuild` to replace the uncommitted export"
    ))
}

fn rebuild_combined_export() -> anyhow::Error {
    changed_folder(
        "the combined export is unfinished; run `engram task-sync export DIRECTORY --rebuild --include-memories --memory-recovery-basis OWN_EXPORT` (where DIRECTORY is this checkout's .engram folder; keep the original selection and `--branch` options if used) using the retained pre-export folder",
    )
}

fn finish_task_only_export(profile: &ExportProfile, data: &DataWorktree) -> anyhow::Error {
    let flags = export_profile_flags(profile, false, Some(data));
    changed_folder(&format!(
        "finish the interrupted task-only write with `engram task-sync export DIRECTORY{flags}` without --include-memories, then commit the folder before exporting with memories"
    ))
}

pub(super) fn unbound_rebuild_basis_required(
    include_memories: bool,
    custom_branch: Option<&str>,
) -> anyhow::Error {
    let recovery =
        task_sync::data_worktree::saved_basis_import_command_for(include_memories, custom_branch);
    TaskSyncRefusal::CommitContextRequired
        .invalid(format!("this rebuild has no admitted comparison basis; commit the rebuilt folder, then run `{recovery}` with your saved pre-merge rebuild envelope"))
        .into()
}

pub(super) fn unconfirmed_note_removal(
    data: &DataWorktree,
    write: &FolderWrite,
    mut was_admitted: impl FnMut(WorkId, &ObjectId) -> Result<bool>,
) -> Result<bool> {
    for (relative, bytes) in &write.files {
        if !relative.starts_with("tasks/") {
            continue;
        }
        let id = task_id(relative)?;
        let Some(bytes) = bytes else { continue };
        let before: TaskDocument = task_sync::parse(bytes.as_bytes())?;
        anyhow::ensure!(before.id == id, "retained task file differs from its id");
        if before.notes.is_empty() && before.decisions.is_empty() {
            continue;
        }
        let current = folder_file_bytes(&data.checkout.join(".engram"), relative)?
            .map(|bytes| task_sync::parse::<TaskDocument>(&bytes))
            .transpose()?;
        if let Some(current) = &current {
            anyhow::ensure!(current.id == id, "task folder file differs from its id");
        }
        let current_note_ids: std::collections::HashSet<&ObjectId> = current
            .as_ref()
            .map_or_default(|task| task.notes.iter().map(|after| &after.id).collect());
        for note in &before.notes {
            if !current_note_ids.contains(&note.id) && !was_admitted(id, &note.id)? {
                return Ok(true);
            }
        }
        let current_decision_ids: std::collections::HashSet<&ObjectId> = current
            .as_ref()
            .map_or_default(|task| task.decisions.iter().map(|after| &after.id).collect());
        for decision in &before.decisions {
            if !current_decision_ids.contains(&decision.id) && !was_admitted(id, &decision.id)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn optional_git_witness<T>(result: Result<Option<T>>) -> Result<Option<T>> {
    match result {
        Err(error)
            if matches!(
                error.downcast_ref::<task_sync::git::QueryFailure>(),
                Some(
                    task_sync::git::QueryFailure::OutputLimit
                        | task_sync::git::QueryFailure::Deadline
                )
            ) =>
        {
            Ok(None)
        }
        other => other,
    }
}

const MAX_REACHABLE_WITNESS_COMMITS: usize = 1024;

#[cfg(test)]
thread_local! {
    pub(super) static WITNESS_COMMIT_LIMIT_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn max_reachable_witness_commits() -> usize {
    #[cfg(test)]
    if let Some(limit) = WITNESS_COMMIT_LIMIT_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    MAX_REACHABLE_WITNESS_COMMITS
}

/// All direct children of `parent` (or root commits when `parent` is `None`)
/// reachable from `tip` within the bounded revision window, including commits
/// merged via a non-first parent. Returns `QueryFailure::OutputLimit` when
/// more than `max_reachable_witness_commits()` commits follow `parent` so
/// explicit `--basis` / `--rebuild` callers treat the witness as unavailable
/// through `optional_git_witness` instead of silently reporting no witness or
/// looping on a self-referential refusal.
pub(super) fn commits_after_parent(
    checkout: &Path,
    tip: &str,
    parent: Option<&str>,
) -> Result<Vec<String>> {
    if let Some(parent) = parent
        && !retained_parent_available(checkout, parent)?
    {
        return Ok(Vec::new());
    }
    let max_commits = max_reachable_witness_commits();
    let probe_limit = max_commits.saturating_add(1).to_string();
    let range = parent.map_or_else(|| tip.to_owned(), |parent| format!("{parent}..{tip}"));
    let bytes = task_sync::git::query(
        checkout,
        &[
            "rev-list",
            "--parents",
            "--reverse",
            "--max-count",
            &probe_limit,
            &range,
        ],
        false,
        None,
        GIT_DEADLINE,
    )?;
    let mut visited = 0usize;
    let mut direct_children = Vec::new();
    for line in std::str::from_utf8(&bytes)?.lines() {
        let mut parts = line.split_whitespace();
        let Some(oid) = parts.next() else {
            continue;
        };
        visited += 1;
        if visited > max_commits {
            return Err(task_sync::git::QueryFailure::OutputLimit.into());
        }
        let parents: Vec<&str> = parts.collect();
        let matches_parent = match parent {
            Some(expected) => parents.as_slice() == [expected],
            None => parents.is_empty(),
        };
        if matches_parent {
            direct_children.push(oid.to_owned());
        }
    }
    Ok(direct_children)
}

#[cfg(test)]
pub(super) fn first_commit_after_parent(
    checkout: &Path,
    tip: &str,
    parent: Option<&str>,
) -> Result<Option<String>> {
    Ok(commits_after_parent(checkout, tip, parent)?
        .into_iter()
        .next())
}

fn retained_parent_available(checkout: &Path, parent: &str) -> Result<bool> {
    let input = format!("{parent}\n");
    let metadata = task_sync::git::query(
        checkout,
        &["cat-file", "--batch-check"],
        false,
        Some(input.as_bytes()),
        GIT_DEADLINE,
    )?;
    let metadata = std::str::from_utf8(&metadata)?;
    if metadata.trim_end() == format!("{parent} missing") {
        return Ok(false);
    }
    anyhow::ensure!(
        metadata.starts_with(&format!("{parent} commit ")),
        "retained export parent is not a commit"
    );
    Ok(true)
}

fn interrupted_rebuild_commit_required(
    profile: &ExportProfile,
    data: &DataWorktree,
) -> anyhow::Error {
    let flags = export_profile_flags(profile, false, Some(data));
    TaskSyncRefusal::CommitContextRequired
        .invalid(format!(
            "run `engram task-sync export DIRECTORY{flags}` to finish the interrupted write before committing and importing"
        ))
        .into()
}

fn held_rebuild_basis_required(
    include_memories: bool,
    custom_branch: Option<&str>,
) -> anyhow::Error {
    let recovery =
        task_sync::data_worktree::saved_basis_import_command_for(include_memories, custom_branch);
    TaskSyncRefusal::IncrementalBasisUnavailable
        .invalid(format!("this rebuild retained held task files outside its exact write proof; commit the rebuilt folder, then run `{recovery}` with your saved pre-merge envelope"))
        .into()
}

/// A folder this host has no head for holds nothing, or exactly the planning
/// this export writes. Anything else is another host's planning, which only
/// an import or an explicit rebuild may replace.
fn require_unoccupied(
    data: &DataWorktree,
    profile: &ExportProfile,
    tree: &TaskTree,
    memories: bool,
) -> Result<()> {
    let folder = data.checkout.join(".engram");
    let envelope = folder.join("project.json");
    let has_envelope = envelope.try_exists().with_context(|| {
        format!(
            "failed to inspect export envelope .engram/project.json at {}; check permissions or restore .engram/project.json from data HEAD and retry export",
            envelope.display()
        )
    })?;
    let has_tasks = match require_tasks_directory(&folder)? {
        Some(tasks) => std::fs::read_dir(&tasks)
            .with_context(|| {
                format!(
                    "failed to list task directory .engram/tasks at {}; check permissions or restore .engram/tasks from data HEAD and retry export",
                    tasks.display()
                )
            })?
            .next()
            .is_some(),
        None => false,
    };
    let occupied = has_envelope || has_tasks;
    if !occupied {
        return Ok(());
    }
    let same = directory::read_resolved_data_folder_profile(&AdmittedRead(data), memories)
        .is_ok_and(|existing| {
            let mut existing = existing.tree.tasks;
            existing.sort_by_key(|task| task.id.0);
            existing == tree.tasks
        });
    if same {
        return Ok(());
    }
    let recovery = saved_basis_import_command_for(memories, data);
    let export_flags = export_profile_flags(profile, memories, Some(data));
    Err(TaskSyncRefusal::DestinationOccupied
        .invalid(format!(
            "the data folder already holds shared planning this host has not imported: import it first (`{recovery}`, or `--empty-basis` for an empty store), or replace it with `engram task-sync export DIRECTORY --rebuild{export_flags}`"
        ))
        .into())
}

/// Check the recorded parent and the scoped status without opening Git task
/// bodies. A retained write at its parent may still be awaiting commit.
fn dirty_pending_confirmation_refusal(first_dirty: &str) -> anyhow::Error {
    changed_folder(&format!(
        "the data folder has uncommitted changes (including {first_dirty}) while an exported commit awaits confirmation: set aside or restore those changes without creating another commit, then retry export to confirm the existing export commit"
    ))
}

fn export_base(
    head: &FolderHead,
    profile: &ExportProfile,
    data: &DataWorktree,
    dirty: &BTreeSet<String>,
    pending: Option<&FolderWrite>,
    memory_files: Option<&Files>,
    recovering: bool,
) -> Result<Option<FolderSource>> {
    let include_memories = memory_files.is_some();
    let moved = || {
        if recovering {
            return changed_folder(
                "restore the admitted tip and retry recovery, or run `engram task-sync export DIRECTORY --rebuild --include-memories --memory-recovery-basis OWN_EXPORT` (where DIRECTORY is this checkout's .engram folder; keep the original selection and `--branch` options if used) to replace your output after preserving newer changes",
            );
        }
        let expected = match pending.and_then(|write| write.parent.as_ref()) {
            Some(ExportParent::Commit(commit)) => Some(commit.as_str()),
            Some(ExportParent::Unborn) => None,
            None => match &head.disk {
                FolderDisk::Committed { commit } => Some(commit.as_str()),
                FolderDisk::Written { from, .. } => Some(from.commit.as_str()),
                FolderDisk::Unbound => None,
            },
        };
        export_basis_mismatch(data, profile, expected, include_memories, pending.is_some())
    };
    if head.rebuild_needs_complete_import() {
        return Err(unbound_rebuild_basis_required(
            include_memories,
            custom_branch_name(data),
        ));
    }
    let folder = data.checkout.join(".engram");
    if let Some(write) = pending {
        if !same_parent(data, write) {
            if let Some(first_dirty) = dirty.iter().next()
                && !recovering
            {
                return Err(dirty_pending_confirmation_refusal(first_dirty));
            }
            return Err(moved());
        }
        for (relative, bytes) in &write.files {
            let written = bytes.as_deref().map(|bytes| fingerprint(bytes.as_bytes()));
            let current = fingerprint_path(&folder, relative)?;
            if current != written {
                let recovery = saved_basis_import_command_for(include_memories, data);
                return Err(changed_folder(&format!(
                    "the folder no longer holds the last export's files: restore them, or preserve the current folder and run `{recovery}`"
                )));
            }
        }
        if let Some(first_extra) = dirty.iter().find(|changed| {
            changed.strip_prefix(".engram/").is_none_or(|relative| {
                !write.files.contains_key(relative) && !write.memory_files.contains_key(relative)
            })
        }) {
            return Err(changed_folder(&format!(
                "the data folder changed beyond the last export's own files (including {first_extra}): commit what it wrote first, then import any other host's changes before exporting"
            )));
        }
        return Ok(match &head.disk {
            FolderDisk::Written { from, .. } => Some(from.clone()),
            _ => None,
        });
    }
    match &head.disk {
        FolderDisk::Committed { commit } if data.head_commit() == Some(commit.as_str()) => {
            if let Some(first_dirty) = dirty.iter().find(|path| {
                path.strip_prefix(".engram/").is_none_or(|relative| {
                    !recovering || !memory_files.is_some_and(|files| files.contains_key(relative))
                })
            }) {
                if recovering {
                    return Err(rebuild_combined_export());
                }
                return Err(changed_folder(&format!(
                    "the data folder has uncommitted changes (including {first_dirty}): commit or restore them (or remove an untracked file), then import any new changes before exporting"
                )));
            }
            Ok(head.import_basis())
        }
        // The old journal can finish at the commit it was written onto.
        // There is no retained proof with which to adopt a later commit.
        FolderDisk::Written { from, files } if data.head_commit() == Some(from.commit.as_str()) => {
            for (&id, expected) in files {
                if fingerprint_on_disk(&folder, id)? != *expected {
                    return Err(moved());
                }
            }
            if dirty.iter().any(|changed| {
                changed != ".engram/project.json"
                    && changed.strip_prefix(".engram/").is_none_or(|relative| {
                        task_id(relative).map_or(true, |id| !files.contains_key(&id))
                    })
            }) {
                return Err(moved());
            }
            Ok(None)
        }
        FolderDisk::Unbound if recovering => Err(rebuild_combined_export()),
        FolderDisk::Unbound => {
            let recovery = saved_basis_import_command_for(include_memories, data);
            let export_flags = export_profile_flags(profile, include_memories, Some(data));
            Err(changed_folder(&format!(
                "the last import or export has no committed comparison basis: commit the shared folder and run `{recovery}` with your saved envelope, or run `engram task-sync export DIRECTORY --rebuild{export_flags}`"
            )))
        }
        _ => Err(moved()),
    }
}

fn export_basis_mismatch(
    data: &DataWorktree,
    profile: &ExportProfile,
    expected: Option<&str>,
    include_memories: bool,
    has_pending: bool,
) -> anyhow::Error {
    let observed = data.head_commit();
    let import_opts = import_flags(include_memories, data);
    let export_opts = export_profile_flags(profile, include_memories, Some(data));
    let rebuild = format!("`engram task-sync export DIRECTORY --rebuild{export_opts}`");
    if observed == expected {
        return changed_folder(&format!(
            "the data folder differs from the last export at HEAD {}; run `engram task-sync import DIRECTORY{import_opts}` first, or {rebuild} to replace the shared folder",
            observed.unwrap_or("(unborn)"),
        ));
    }
    let reason = format!(
        "data HEAD {} does not match the admitted export basis {}",
        observed.unwrap_or("(unborn)"),
        expected.unwrap_or("(unborn)"),
    );
    if let (Some(expected), Some(observed)) = (expected, observed) {
        // Recommend ordinary import only when Git proves that it can start
        // from the recorded commit and no unconfirmed export journal is
        // pending. When an unconfirmed export journal exists, ordinary import
        // refuses because current HEAD cannot confirm that exact export, so
        // guide the caller to saved-basis import instead.
        if task_sync::ledger::oid(expected).is_ok()
            && task_sync::git::query(
                &data.checkout,
                &["merge-base", "--is-ancestor", expected, observed],
                false,
                None,
                GIT_DEADLINE,
            )
            .is_ok()
        {
            if has_pending {
                let saved_basis = saved_basis_import_command_for(include_memories, data);
                return changed_folder(&format!(
                    "{reason}; run `{saved_basis}` with your saved envelope first, or {rebuild} to replace the shared folder"
                ));
            }
            return changed_folder(&format!(
                "{reason}; run `engram task-sync import DIRECTORY{import_opts}` first, or {rebuild} to replace the shared folder"
            ));
        }
        return changed_folder(&format!(
            "{reason}; restore the data branch to {expected} and retry, or run {rebuild} to replace the shared folder"
        ));
    }
    changed_folder(&format!(
        "{reason}; run {rebuild} to replace the shared folder"
    ))
}

fn changed_folder(reason: &str) -> anyhow::Error {
    TaskSyncRefusal::IncrementalBasisUnavailable
        .invalid(reason.to_owned())
        .into()
}

fn written_disk(from: FolderSource, files: &Files) -> Result<FolderDisk> {
    let mut written = BTreeMap::new();
    for (relative, bytes) in files {
        let after = bytes.as_deref().map(|bytes| fingerprint(bytes.as_bytes()));
        written.insert(task_id(relative)?, after);
    }
    Ok(FolderDisk::Written {
        from,
        files: written,
    })
}

fn folder_root(tasks: &[TaskDocument]) -> Result<(InventoryRoot, u64)> {
    Ok((
        tasks
            .iter()
            .try_fold(InventoryRoot::ZERO, InventoryRoot::including)?,
        u64::try_from(tasks.len())?,
    ))
}

/// A task file's content fingerprint: a comparison of bytes, not an identity.
fn fingerprint(bytes: &[u8]) -> String {
    ObjectId::from_canonical_bytes(bytes).to_string()
}

/// The fingerprint of the file an export writes for `document`.
///
/// # Errors
/// Refuses a document that cannot be encoded.
pub(super) fn written_fingerprint(document: &TaskDocument) -> Result<String> {
    Ok(fingerprint(&task_sync::pretty(document)?))
}

fn task_id(relative: &str) -> Result<WorkId> {
    relative
        .strip_prefix("tasks/")
        .and_then(|name| name.strip_suffix(".json"))
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .map(WorkId)
        .context("folder write names a path outside the task folder layout")
}

/// One task file's content fingerprint as it is on disk, `None` if absent.
fn fingerprint_on_disk(folder: &Path, id: WorkId) -> Result<Option<String>> {
    fingerprint_path(folder, &path(id))
}

/// One folder file's content fingerprint as it is on disk, `None` if absent.
fn fingerprint_path(folder: &Path, relative: &str) -> Result<Option<String>> {
    Ok(folder_file_bytes(folder, relative)?
        .as_deref()
        .map(fingerprint))
}

fn escape_display_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

fn folder_file_bytes(folder: &Path, relative: &str) -> Result<Option<Vec<u8>>> {
    let file = folder.join(relative);
    let display = escape_display_path(relative);
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::Error::from(error).context(format!(
            "failed to inspect task folder file .engram/{display}; check permissions or restore the committed file from data HEAD and retry export"
        ))),
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            Err(TaskSyncRefusal::DestinationNotFile
                .invalid(format!(
                    "task folder entry must be an ordinary file: .engram/{display}; replace or remove the non-regular entry in the data worktree, commit the repair on the data branch if it is tracked, then retry export"
                ))
                .into())
        }
        Ok(meta) if meta.len() > directory::MAX_FILE_BYTES => {
            Err(TaskSyncRefusal::DestinationFileLimit
                .invalid(format!(
                    "task folder file is larger than the per-file limit: .engram/{display} ({} bytes > {} bytes); restore or reduce the oversized file in the data worktree, commit the repair on the data branch if it is tracked, then retry export",
                    meta.len(),
                    directory::MAX_FILE_BYTES
                ))
                .into())
        }
        Ok(_) => Ok(Some(std::fs::read(&file).with_context(|| {
            format!(
                "failed to read task folder file .engram/{display}; check permissions or restore the committed file from data HEAD and retry export"
            )
        })?)),
    }
}

type Files = BTreeMap<String, Option<String>>;

/// Each path's content fingerprint as planning read it, `None` if absent.
type Preimages = BTreeMap<String, Option<String>>;

const GIT_DEADLINE: Duration = Duration::from_secs(60);

#[cfg(test)]
type ExportRetainHook = fn() -> Result<()>;

#[cfg(test)]
thread_local! {
    /// Task files this thread read from the folder on disk.
    pub(super) static FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static BEFORE_EXPORT_PREIMAGES: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once an export is planned, before it looks at the folder again.
    pub(super) static AFTER_EXPORT_PLAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_EXPORT_RETAIN: std::cell::Cell<Option<ExportRetainHook>> =
        const { std::cell::Cell::new(None) };
}

fn path(id: WorkId) -> String {
    format!("tasks/{}.json", id.0)
}

fn require_tasks_directory(folder: &Path) -> Result<Option<std::path::PathBuf>> {
    let directory = folder.join("tasks");
    match std::fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::Error::from(error).context(format!(
            "failed to inspect task directory .engram/tasks at {}; check permissions or restore .engram/tasks from data HEAD and retry export",
            directory.display()
        ))),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(
            TaskSyncRefusal::DestinationNotDirectory
                .invalid(
                    "task folder .engram/tasks is not an ordinary directory; replace or remove the non-directory entry, commit the repair on the data branch if it is tracked, then retry export",
                )
                .into(),
        ),
        Ok(_) => Ok(Some(directory)),
    }
}

fn task_file_exists(folder: &Path, id: WorkId) -> Result<bool> {
    let relative = path(id);
    let target = folder.join(&relative);
    target.try_exists().with_context(|| {
        format!(
            "failed to inspect task file .engram/{} at {}; check permissions or restore the task file from data HEAD and retry export",
            escape_display_path(&relative),
            target.display()
        )
    })
}

fn task_references(document: &TaskDocument) -> impl Iterator<Item = WorkId> + '_ {
    document
        .parent_id
        .into_iter()
        .chain(document.prerequisites.iter().copied())
        .chain(document.superseded_by)
}

/// On a rebuild, a held task another host removed, which this host kept
/// because it worked on it, goes back into the folder with this host's
/// version once a task the rebuild writes names it: the removal is held again
/// at every import, so the folder could otherwise never carry that reference.
/// The returned task is written and superseded like a conflicted held one,
/// and so is any removed task a returned one names in turn.
fn return_named_removals(
    plan: &mut FolderExportPlan,
    data: &DataWorktree,
    project: &ProjectId,
) -> Result<()> {
    let Some((_, head)) = plan.head.as_ref().filter(|_| plan.complete) else {
        return Ok(());
    };
    // The rebuild names the missing commit itself.
    let Some(source) = head.source.as_ref() else {
        return Ok(());
    };
    let folder = data.checkout.join(".engram");
    let has_tasks_dir = require_tasks_directory(&folder)?.is_some();
    let mut missing = Vec::new();
    for &id in head.pending.keys() {
        if !plan.conflicted.contains(&id) && (!has_tasks_dir || !task_file_exists(&folder, id)?) {
            missing.push(id);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let removed = task_sync::git::read_tasks_at(
        &data.checkout,
        project,
        &source.commit,
        missing,
        GIT_DEADLINE,
    )?
    .into_iter()
    .filter(|(_, document)| document.is_none())
    .map(|(id, _)| id)
    .collect::<BTreeSet<_>>();
    // Every task the rebuild writes with this host's version: one not held,
    // and a held one whose planning changed here too.
    let mut to_return = plan
        .changes
        .iter()
        .filter(|(id, _)| !head.pending.contains_key(*id) || plan.conflicted.contains(*id))
        .filter_map(|(_, document)| document.as_ref())
        .flat_map(task_references)
        .filter(|id| removed.contains(id))
        .collect::<Vec<_>>();
    let mut returned = BTreeSet::new();
    while let Some(id) = to_return.pop() {
        if let Some(Some(document)) = plan.changes.get(&id)
            && returned.insert(id)
        {
            to_return.extend(task_references(document).filter(|id| removed.contains(id)));
        }
    }
    plan.conflicted.extend(&returned);
    plan.held_owed.retain(|id| !returned.contains(id));
    Ok(())
}

const WITHHELD_TARGET: &str =
    "retirement target is withheld from the folder. Retry after the task is published";

/// A memory key whose historical task target the last import holds while the
/// folder this export writes lacks that task's file, as when another host's
/// removal of it is held, is withheld whole: a receiving host could not
/// resolve that target. A held task this export rewrites with this host's
/// version is disclosed, and so is one a complete export restores from the
/// commit the last import read. A key the folder already holds stays in it
/// whatever this export captures, so withholding it could not keep the
/// target out of view: the export refuses, before anything is written.
fn withhold_targets_held_out(
    plan: &FolderExportPlan,
    data: &DataWorktree,
    project: &ProjectId,
    selected: &BTreeMap<String, task_sync::memories::KeyHistory>,
    memories: &mut task_sync::memories::ExportOutcome,
) -> Result<()> {
    let Some((_, head)) = &plan.head else {
        return Ok(());
    };
    let folder = data.checkout.join(".engram");
    let has_tasks_dir = require_tasks_directory(&folder)?.is_some();
    let mut missing = Vec::new();
    for &id in head.pending.keys() {
        if !plan.conflicted.contains(&id) && (!has_tasks_dir || !task_file_exists(&folder, id)?) {
            missing.push(id);
        }
    }
    let mut absent = BTreeSet::new();
    match head.source.as_ref() {
        // A complete export restores a held task's missing file from the
        // commit the last import read: only one that commit lacks stays out.
        Some(source) if plan.complete && !missing.is_empty() => {
            for (id, document) in task_sync::git::read_tasks_at(
                &data.checkout,
                project,
                &source.commit,
                missing,
                GIT_DEADLINE,
            )? {
                if document.is_none() {
                    absent.insert(id);
                }
            }
        }
        _ => absent.extend(missing),
    }
    if absent.is_empty() {
        return Ok(());
    }
    let target_held_out = |history: &task_sync::memories::KeyHistory| {
        history
            .revisions
            .values()
            .find_map(|revision| match &revision.provenance.retiring_target {
                Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. })
                    if absent.contains(work_id) =>
                {
                    Some(*work_id)
                }
                _ => None,
            })
    };
    if let Some((key, target)) = selected
        .iter()
        .find_map(|(key, history)| target_held_out(history).map(|target| (key, target)))
    {
        return Err(TaskSyncRefusal::RemovedPlanning
            .invalid(format!(
                "memory key {key} is already in the folder and retires with task {}, whose removal by another host the last import held, so the folder would publish the key without its target: decide that held removal first, as the import that held it names, then export memories again",
                target.0
            ))
            .into());
    }
    let withheld = memories
        .keys
        .iter()
        .filter(|(_, history)| target_held_out(history).is_some())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for key in withheld {
        memories.keys.remove(&key);
        memories.withheld.push(task_sync::memories::WithheldKey {
            key,
            reason: WITHHELD_TARGET.into(),
        });
    }
    Ok(())
}

/// Only the changed tasks, against a folder already proved the recorded one
/// and holding `stored` bytes of task files: each changed task's old file is
/// read alone for the root arithmetic and the folder's stored size. Returns
/// also each written path's preimage as planning read it, so that a change
/// made to it after planning is never overwritten.
fn incremental(
    plan: &FolderExportPlan,
    head: &FolderHead,
    data: &DataWorktree,
    parent_paths: &ExportParentPaths,
) -> Result<(Files, InventoryRoot, u64, u64, Preimages)> {
    #[cfg(test)]
    if let Some(hook) = BEFORE_EXPORT_PREIMAGES.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let folder = data.checkout.join(".engram");
    let folder = folder.as_path();
    let mut files = Files::new();
    let mut read = Preimages::new();
    let mut root = head.inventory_root;
    let mut count = head.task_count;
    let mut task_bytes = head.task_bytes;
    for (&id, document) in &plan.changes {
        let old = read_on_disk(folder, id, Some(parent_paths))?;
        // A file that already holds this document is not rewritten: it is
        // neither written nor recorded as written, so no later import can
        // mistake its absence from a commit's changes for a discarded write.
        if old.as_ref().map(|(old, _, _)| old) == document.as_ref() {
            continue;
        }
        read.insert(
            path(id),
            old.as_ref().map(|(_, _, fingerprint)| fingerprint.clone()),
        );
        if let Some((old, stored, _)) = old {
            root = root.excluding(&old)?;
            count = count
                .checked_sub(1)
                .context("folder task count is inconsistent")?;
            task_bytes = task_bytes.saturating_sub(stored);
        }
        let bytes = document
            .as_ref()
            .map(|document| {
                Ok::<_, anyhow::Error>(String::from_utf8(task_sync::pretty(document)?)?)
            })
            .transpose()?;
        if let Some(document) = document {
            root = root.including(document)?;
            count += 1;
        }
        if let Some(bytes) = &bytes {
            task_bytes += u64::try_from(bytes.len())?;
        }
        files.insert(path(id), bytes);
    }
    Ok((files, root, count, task_bytes, read))
}

impl LocalWorkService {
    /// The folder as this export would leave it, checked as one graph where
    /// it can differ from any admitted one: the tasks the last import held,
    /// whose documents are the other host's rather than this host's, beside
    /// the planned writes, over the connected components they touch. Only
    /// the held tasks' own files are read from the folder.
    fn validate_beside_held(
        &self,
        head: &FolderHead,
        profile: &ExportProfile,
        data: &DataWorktree,
        files: &Files,
        include_memories: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let folder = data.checkout.join(".engram");
        let has_tasks_dir = require_tasks_directory(&folder)?.is_some();
        let mut held_documents = BTreeMap::new();
        for &id in head.pending.keys() {
            let document = if has_tasks_dir {
                on_disk(&folder, id)?.map(|(document, _)| document)
            } else {
                None
            };
            held_documents.insert(id, document);
        }
        let mut written = BTreeMap::new();
        for (relative, bytes) in files {
            let document = bytes
                .as_deref()
                .map(|bytes| task_sync::parse::<TaskDocument>(bytes.as_bytes()))
                .transpose()?;
            written.insert(task_id(relative)?, document);
        }
        self.read_store_at(now)?
            .check_task_sync_folder_beside_held(
                &self.project_id,
                profile,
                &held_documents,
                &written,
            )
            .map_err(|error| {
                invalid_held_export(
                    error,
                    &held_documents,
                    profile,
                    &written,
                    include_memories,
                    Some(data),
                )
            })
    }
}

/// One task document as it is in the folder, read alone, with the bytes its
/// file holds.
fn on_disk(folder: &Path, id: WorkId) -> Result<Option<(TaskDocument, u64)>> {
    Ok(read_on_disk(folder, id, None)?.map(|(task, stored, _)| (task, stored)))
}

/// Return the size of the matching Git preimage. The caller keeps the raw
/// checkout bytes for its replay fingerprint.
fn require_parent_preimage(
    parent_paths: &ExportParentPaths,
    relative: &str,
    bytes: Option<&[u8]>,
) -> Result<usize> {
    if parent_paths.matches(relative, bytes)? {
        return Ok(bytes.map_or(0, <[u8]>::len));
    }
    if let Some(bytes) = bytes
        && let Ok(text) = std::str::from_utf8(bytes)
        && text.contains("\r\n")
    {
        let lf = text.replace("\r\n", "\n");
        if parent_paths.matches(relative, Some(lf.as_bytes()))? {
            return Ok(lf.len());
        }
    }
    Err(changed_folder(&format!(
        "the data folder's {relative} differs from the admitted commit; nothing was written. Commit and import the edit, or set it aside and restore the file from the admitted commit before exporting again"
    )))
}

/// One task file read once: its document, stored size and content
/// fingerprint, `None` if absent.
fn read_on_disk(
    folder: &Path,
    id: WorkId,
    parent_paths: Option<&ExportParentPaths>,
) -> Result<Option<(TaskDocument, u64, String)>> {
    let relative = path(id);
    let bytes = folder_file_bytes(folder, &relative)?;
    let stored = match parent_paths {
        Some(parent_paths) => require_parent_preimage(parent_paths, &relative, bytes.as_deref())?,
        None => bytes.as_deref().map_or(0, <[u8]>::len),
    };
    let Some(bytes) = bytes else { return Ok(None) };
    #[cfg(test)]
    FILE_READS.with(|count| count.set(count.get() + 1));
    let display = escape_display_path(&relative);
    let task: TaskDocument = task_sync::parse(&bytes).map_err(|error| {
        TaskSyncRefusal::InvalidGraph
            .invalid(format!(
                "invalid task document at .engram/{display} ({error:#}); restore or repair the task file (commit the repair on the data branch if it is tracked) before retrying export"
            ))
    })?;
    if task.id != id {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid(format!(
                "task filename/id mismatch: .engram/{display} contains task {}; repair or restore the task file so its filename matches its id (commit the repair on the data branch if it is tracked) before retrying export",
                task.id.0
            ))
            .into());
    }
    Ok(Some((task, u64::try_from(stored)?, fingerprint(&bytes))))
}

/// Planned ref-only export for `engram task-sync sync`: computed purely from
/// SQLite and Git objects at the admitted sync tip without reading or writing
/// any shared data checkout.
pub(super) struct SyncRefExportPlan {
    pub(super) cut: task_sync::progress::ExportCut,
    pub(super) withheld_tasks: Vec<super::WithheldTask>,
    pub(super) withheld: Vec<task_sync::memories::WithheldKey>,
    pub(super) admitted: Option<PlannedSyncRefCommit>,
    pub(super) deferred: Option<DeferredPlanning>,
}

/// Edits the export intentionally left for the restoring merge. This
/// includes plans whose other files already matched the private tip.
#[derive(Clone, Debug, serde::Deserialize, Serialize)]
pub(super) struct DeferredPlanning {
    pub(super) cut: task_sync::progress::ExportCut,
    pub(super) tasks: BTreeSet<WorkId>,
}

/// Exact file postimages and head metadata ready to be committed to a detached
/// sync ref via compare-and-swap and then confirmed in SQLite.
pub(super) struct PlannedSyncRefCommit {
    pub(super) paths: BTreeMap<String, Option<Vec<u8>>>,
    pub(super) added_paths: Vec<String>,
    pub(super) next_head: FolderHead,
    pub(super) task_bytes: u64,
    pub(super) changes: BTreeMap<WorkId, Option<TaskDocument>>,
}

impl LocalWorkService {
    /// Plan an incremental ref-only export for `engram task-sync sync` directly
    /// against Git objects at `tip` on `sync_ref`, without touching any shared
    /// data worktree on disk.
    #[cfg(test)]
    pub(super) fn plan_sync_ref_export(
        &self,
        repo: &Path,
        sync_ref: &str,
        tip: &str,
        profile: &ExportProfile,
        include_memories: bool,
        now: DateTime<Utc>,
    ) -> Result<SyncRefExportPlan> {
        self.plan_sync_ref_export_with_basis(
            repo,
            sync_ref,
            tip,
            profile,
            include_memories,
            None,
            None,
            &BTreeSet::new(),
            None,
            now,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "shared ref-only export planner with optional cached basis and memories"
    )]
    pub(super) fn plan_sync_ref_export_with_basis(
        &self,
        repo: &Path,
        sync_ref: &str,
        tip: &str,
        profile: &ExportProfile,
        include_memories: bool,
        known_basis: Option<&directory::FolderBasis>,
        known_memories: Option<&BTreeMap<String, crate::task_sync::memories::KeyHistory>>,
        selection_holds: &BTreeSet<WorkId>,
        pending_merge: Option<(&str, &mut task_sync::folder_resolution::PendingPlanning)>,
        now: DateTime<Utc>,
    ) -> Result<SyncRefExportPlan> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        task_sync::data_worktree::check_ref_at(repo, sync_ref, tip)?;
        let committed_basis = match known_basis {
            Some(basis) => std::borrow::Cow::Borrowed(basis),
            None => std::borrow::Cow::Owned(
                directory::committed_folder_basis_in(repo, tip)?
                    .context("the sync branch commit is missing .engram/project.json")?,
            ),
        };
        if committed_basis.project_id != self.project_id {
            return Err(TaskSyncRefusal::OriginMismatch
                .invalid("the sync branch belongs to a different project")
                .into());
        }
        if committed_basis.memory_capable && !include_memories {
            return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
                .invalid("the committed data branch carries the memory component: sync with --include-memories")
                .into());
        }
        let lookup = ExportProfile {
            include_notes: profile.include_notes,
            origin_machine: None,
        };
        let (previous_id, previous_head) = self
            .task_sync_folder_head(&lookup, now)?
            .context("import the committed data folder to enroll this host before syncing")?;
        if previous_head.rebuild_needs_complete_import() {
            return Err(unbound_rebuild_basis_required(include_memories, None));
        }
        let source = previous_head.import_basis().filter(|b| b.commit == tip).ok_or_else(|| {
            changed_folder(
                "the sync branch tip does not match this host's confirmed folder head; retry sync",
            )
        })?;

        let committed_memories = if include_memories {
            Some(match known_memories {
                Some(cached) => std::borrow::Cow::Borrowed(cached),
                None => std::borrow::Cow::Owned(task_sync::git::read_memory_snapshot(
                    repo,
                    &self.project_id,
                    tip,
                )?),
            })
        } else {
            None
        };
        let read_held = || {
            task_sync::git::read_tasks_at(
                repo,
                &self.project_id,
                tip,
                previous_head.pending.keys().copied(),
                GIT_DEADLINE,
            )
        };
        let mut retained = BTreeMap::new();
        let (pending_merge, planning) = pending_merge.unzip();
        let (mut plan, captured) = if let Some(planning) = planning {
            retained = read_held()?;
            self.read_store_at(now)?.plan_task_sync_pending_export(
                &self.project_id,
                profile,
                committed_memories.as_deref(),
                now,
                &retained,
                planning,
            )?
        } else if let Some(known) = &committed_memories {
            let (plan, captured) = self
                .read_store_at(now)?
                .plan_task_sync_folder_export_with_memory_confirmation(
                    &self.project_id,
                    profile,
                    false,
                    known,
                    &BTreeMap::new(),
                    None,
                    FolderExportTarget::SyncRef(selection_holds),
                )?;
            (plan, Some(captured))
        } else {
            let plan = self
                .read_store_at(now)?
                .plan_task_sync_folder_export_with_confirmation(
                    &self.project_id,
                    profile,
                    false,
                    None,
                    FolderExportTarget::SyncRef(selection_holds),
                )?;
            (plan, None)
        };
        let memories = committed_memories.zip(captured);
        anyhow::ensure!(
            plan.head.as_ref().is_some_and(|(id, _)| id == &previous_id),
            "SQLite basis moved during export. Retry sync"
        );

        anyhow::ensure!(
            !plan.complete,
            "sync ref-only export requires an enrolled incremental folder head"
        );

        let changed_ids = plan.changes.keys().copied().collect::<Vec<_>>();
        let old_tasks = if changed_ids.is_empty() {
            BTreeMap::new()
        } else {
            task_sync::git::read_tasks_with_sizes_at(
                repo,
                &self.project_id,
                tip,
                changed_ids,
                GIT_DEADLINE,
            )?
        };
        plan.changes.retain(|id, document| {
            old_tasks
                .get(id)
                .and_then(Option::as_ref)
                .map(|(doc, _)| doc)
                != document.as_ref()
        });
        // The graph validator starts from native planning. Overlay every
        // held or deferred file with its actual parent version (including
        // absence), just as the export will leave it. Memory targets must
        // see the same membership.
        if pending_merge.is_none() && (!plan.changes.is_empty() || memories.is_some()) {
            retained = read_held()?;
        }
        // A local edit withheld behind a selection need not itself be
        // pending. The export still leaves its parent version in Git.
        if !plan.withheld_tasks.is_empty() {
            retained.extend(task_sync::git::read_tasks_at(
                repo,
                &self.project_id,
                tip,
                plan.withheld_tasks.keys().copied(),
                GIT_DEADLINE,
            )?);
        }
        let mut deferred = match pending_merge {
            Some(incoming) => defer_until_restored(
                &mut plan.changes,
                &old_tasks,
                &retained,
                repo,
                &self.project_id,
                incoming,
            )?,
            None => BTreeMap::new(),
        };
        for &id in deferred.keys() {
            let parent = old_tasks.get(&id).and_then(Option::as_ref);
            retained.insert(id, parent.map(|(doc, _)| doc.clone()));
        }
        if !retained.is_empty() && (!plan.changes.is_empty() || !deferred.is_empty()) {
            let store = self.read_store_at(now)?;
            let mut recheck = false;
            if !plan.changes.is_empty() {
                let proposed = store.task_sync_folder_export_tree(
                    &self.project_id,
                    profile,
                    &retained,
                    &plan.changes,
                )?;
                if let Err(error) = proposed.validate_stored() {
                    if deferred.is_empty()
                        || !defer_interacting_edits(
                            &proposed,
                            &old_tasks,
                            &mut plan.changes,
                            &mut retained,
                            &mut deferred,
                        )
                    {
                        return Err(invalid_held_export(
                            error,
                            &retained,
                            profile,
                            &plan.changes,
                            include_memories,
                            None,
                        ));
                    }
                    recheck = true;
                }
            }
            if let Some(incoming) = pending_merge
                && !deferred.is_empty()
            {
                let changed = super::task_sync_sync::changed_task_paths(repo, tip, incoming)?;
                // A restoration can close a cycle through a deferred edge
                // without touching the same file. Check the changed peer
                // paths against those local edits before taking a fast
                // forward. On incompatibility the ordinary merge needs both
                // operands to offer an editable graph conflict.
                let changed = changed
                    .iter()
                    .map(|path| task_sync::git::task_path(path))
                    .collect::<Result<Vec<_>>>()?;
                let needs_merge = if changed.iter().any(|id| deferred.contains_key(id)) {
                    true
                } else {
                    let incoming_tasks = task_sync::git::read_tasks_at(
                        repo,
                        &self.project_id,
                        incoming,
                        changed,
                        GIT_DEADLINE,
                    )?;
                    store
                        .task_sync_folder_export_tree(
                            &self.project_id,
                            profile,
                            &incoming_tasks,
                            &deferred,
                        )?
                        .validate_stored()
                        .is_err()
                };
                if needs_merge {
                    include_restoration_edits(
                        &store,
                        repo,
                        incoming,
                        &mut plan,
                        &mut retained,
                        std::mem::take(&mut deferred),
                    )?;
                    recheck = true;
                }
            }
            if recheck {
                store
                    .check_task_sync_folder_beside_held(
                        &self.project_id,
                        profile,
                        &retained,
                        &plan.changes,
                    )
                    .map_err(|error| {
                        invalid_held_export(
                            error,
                            &retained,
                            profile,
                            &plan.changes,
                            include_memories,
                            None,
                        )
                    })?;
            }
        }
        let mut files: Files = BTreeMap::new();
        let mut root = previous_head.inventory_root;
        let mut count = previous_head.task_count;
        let mut task_bytes = previous_head.task_bytes;
        for (&id, document) in &plan.changes {
            let old = old_tasks.get(&id).and_then(|entry| entry.as_ref());
            if let Some((old_doc, old_bytes)) = old {
                root = root.excluding(old_doc)?;
                count = count
                    .checked_sub(1)
                    .context("folder task count is inconsistent")?;
                task_bytes = task_bytes.saturating_sub(*old_bytes);
            }
            let bytes = document
                .as_ref()
                .map(|doc| Ok::<_, anyhow::Error>(String::from_utf8(task_sync::pretty(doc)?)?))
                .transpose()?;
            if let Some(doc) = document {
                root = root.including(doc)?;
                count += 1;
            }
            if let Some(bytes) = &bytes {
                task_bytes = task_bytes.saturating_add(u64::try_from(bytes.len())?);
            }
            files.insert(path(id), bytes);
        }

        let (memory_bytes, memory_files, withheld) =
            if let Some((committed_memories, mut captured)) = memories {
                withhold_targets_held_out_in_commit(&retained, &committed_memories, &mut captured)?;
                let mut complete = committed_memories.as_ref().clone();
                complete.extend(captured.keys.clone());
                let bytes = memory_directory::preflight_component_in_memory(
                    &committed_memories,
                    &complete,
                    &self.project_id,
                    None,
                )?;
                let files = memory_directory::publication_changes_in_memory(
                    &committed_memories,
                    &complete,
                )?;
                (Some(bytes), files, captured.withheld)
            } else {
                (None, BTreeMap::new(), Vec::new())
            };
        let route_unchanged = files.is_empty();
        let disk = written_disk(source, &files)?;
        let mut exported = previous_head.exported.clone();
        for (relative, bytes) in &files {
            exported.insert(
                task_id(relative)?,
                bytes.as_deref().map(|b| fingerprint(b.as_bytes())),
            );
        }
        let deferred = (!deferred.is_empty()).then(|| DeferredPlanning {
            cut: plan.cut.clone(),
            tasks: deferred.into_keys().collect(),
        });
        let next_head = FolderHead {
            project_id: self.project_id.clone(),
            profile: profile.clone(),
            previous: Some(previous_id),
            reason: FolderHeadReason::Export,
            inventory_root: root,
            task_count: count,
            task_bytes,
            cut: plan.cut.clone(),
            decision_position: plan.decision_position,
            source: previous_head.source.clone(),
            disk,
            pending: previous_head
                .pending
                .iter()
                .filter(|(id, _)| !plan.conflicted.contains(id))
                .map(|(id, fp)| (*id, fp.clone()))
                .collect(),
            unexported: plan
                .held_owed
                .into_iter()
                .chain(
                    deferred
                        .iter()
                        .flat_map(|edits| edits.tasks.iter().copied()),
                )
                .collect(),
            rewritten: previous_head.rewritten,
            exported,
        };

        let basis = IncrementalBasis {
            format: INCREMENTAL_FORMAT.into(),
            inventory_root: root,
            task_count: count,
            cut: plan.cut.clone(),
        };
        let envelope = if route_unchanged {
            if memory_bytes.is_some() {
                let raw = task_sync::git::query(
                    repo,
                    &["show", &format!("{tip}:.engram/project.json")],
                    false,
                    None,
                    GIT_DEADLINE,
                )?;
                directory::memory_capability_bytes_from_slice(&raw)?
            } else {
                None
            }
        } else {
            Some(directory::incremental_envelope(
                &plan.project,
                profile,
                basis,
                memory_bytes.is_some(),
            )?)
        };
        if let Some(envelope) = envelope {
            files.insert("project.json".into(), Some(String::from_utf8(envelope)?));
        }

        let policy_bytes = task_sync::data_worktree::policy_bytes_in(repo, tip)?;
        let (committed_envelope_bytes, committed_memory_sizes) =
            task_sync::data_worktree::committed_envelope_and_memory_sizes_in(repo, tip)?;
        let retained_envelope_bytes = if files.contains_key("project.json") {
            0
        } else {
            committed_envelope_bytes
        };
        let exact_memory_bytes = if memory_bytes.is_some() {
            let mut total: u64 = committed_memory_sizes.values().copied().sum();
            for (rel, body) in &memory_files {
                if let Some(old_len) = committed_memory_sizes.get(rel).copied() {
                    total = total.saturating_sub(old_len);
                }
                if let Some(new_body) = body {
                    total = total.saturating_add(u64::try_from(new_body.len())?);
                }
            }
            total
        } else {
            0
        };
        directory::admit_written(
            &files,
            count,
            task_bytes,
            policy_bytes
                .saturating_add(retained_envelope_bytes)
                .saturating_add(exact_memory_bytes),
        )?;

        let all_keys = files
            .keys()
            .chain(memory_files.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        let parent_paths =
            ExportParentPaths::read(repo, &self.project_id, Some(tip), all_keys, GIT_DEADLINE)?;
        let mut admitted_paths: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        let mut added_paths: Vec<String> = Vec::new();
        let mut confirmed_changes: BTreeMap<WorkId, Option<TaskDocument>> = BTreeMap::new();
        for (relative, bytes) in files.iter().chain(&memory_files) {
            if !parent_paths.matches(relative, bytes.as_deref().map(str::as_bytes))? {
                if bytes.is_some() && parent_paths.matches(relative, None)? {
                    added_paths.push(relative.clone());
                }
                admitted_paths.insert(
                    relative.clone(),
                    bytes.as_ref().map(|s| s.as_bytes().to_vec()),
                );
                if relative.starts_with("tasks/") {
                    let id = task_id(relative)?;
                    let doc = bytes
                        .as_deref()
                        .map(|text| task_sync::parse::<TaskDocument>(text.as_bytes()))
                        .transpose()?;
                    confirmed_changes.insert(id, doc);
                }
            }
        }
        let withheld_tasks = plan
            .withheld_tasks
            .into_iter()
            .map(|(task, blocked_by)| super::WithheldTask { task, blocked_by })
            .collect();
        if admitted_paths.is_empty() {
            return Ok(SyncRefExportPlan {
                cut: plan.cut,
                withheld_tasks,
                deferred,
                withheld,
                admitted: None,
            });
        }
        Ok(SyncRefExportPlan {
            cut: plan.cut,
            withheld_tasks,
            deferred,
            withheld,
            admitted: Some(PlannedSyncRefCommit {
                paths: admitted_paths,
                added_paths,
                next_head,
                task_bytes,
                changes: confirmed_changes,
            }),
        })
    }

    /// Record the planned ref-only export head in SQLite after its commit has
    /// been atomically published to `sync_ref` (or recovered from write-ahead
    /// export intent after a post-CAS crash), returning the confirmation proof
    /// for the confirming import.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_and_confirm_sync_ref_export_parts(
        &self,
        new_commit: &str,
        next_head: FolderHead,
        task_bytes: u64,
        changes: BTreeMap<WorkId, Option<TaskDocument>>,
        include_memories: bool,
        now: DateTime<Utc>,
        publish_ref: impl FnOnce() -> Result<()>,
    ) -> Result<FolderExportConfirmation> {
        let mut recorded_head: Option<(ObjectId, FolderHead)> = None;
        self.lock_store_at(now)?
            .record_task_sync_folder_publication(
                Some(next_head),
                None,
                include_memories,
                now,
                |head| {
                    let (id, head) = head.context("new sync export head missing")?;
                    publish_ref()?;
                    recorded_head = Some((id.clone(), head.clone()));
                    Ok(())
                },
            )?;
        let (expected, head) = recorded_head.context("recorded sync export head missing")?;
        let explicit_rebuild = head.reason == FolderHeadReason::Rebuild;
        Ok(FolderExportConfirmation {
            expected,
            head,
            commit: new_commit.to_owned(),
            task_bytes,
            changes,
            explicit_rebuild,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn confirm_sync_ref_export_parts(
        &self,
        repo: &Path,
        sync_ref: &str,
        new_commit: &str,
        next_head: FolderHead,
        task_bytes: u64,
        changes: BTreeMap<WorkId, Option<TaskDocument>>,
        include_memories: bool,
        now: DateTime<Utc>,
    ) -> Result<FolderExportConfirmation> {
        self.publish_and_confirm_sync_ref_export_parts(
            new_commit,
            next_head,
            task_bytes,
            changes,
            include_memories,
            now,
            || {
                task_sync::data_worktree::check_ref_contains_commit(repo, sync_ref, new_commit)?;
                Ok(())
            },
        )
    }
}

// If an old task still requires B, exporting B's new dependency on that
// task alone can form a cycle. Follow both the proposed and parent edges,
// including unchanged intermediates. Leave disconnected edits in the merge.
fn defer_interacting_edits(
    proposed: &TaskTree,
    old_tasks: &BTreeMap<WorkId, Option<(TaskDocument, u64)>>,
    written: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    retained: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    deferred: &mut BTreeMap<WorkId, Option<TaskDocument>>,
) -> bool {
    let mut neighbours = BTreeMap::<WorkId, Vec<WorkId>>::new();
    for doc in proposed
        .tasks
        .iter()
        .chain(old_tasks.values().flatten().map(|(doc, _)| doc))
    {
        for target in task_references(doc) {
            neighbours.entry(doc.id).or_default().push(target);
            neighbours.entry(target).or_default().push(doc.id);
        }
    }
    let mut connected = deferred.keys().copied().collect::<BTreeSet<_>>();
    let mut stack = deferred.keys().copied().collect::<Vec<_>>();
    while let Some(id) = stack.pop() {
        for &other in neighbours.get(&id).into_iter().flatten() {
            if connected.insert(other) {
                stack.push(other);
            }
        }
    }
    let before = written.len();
    written.retain(|id, next| {
        if !connected.contains(id) {
            return true;
        }
        let prior = old_tasks
            .get(id)
            .and_then(Option::as_ref)
            .map(|(doc, _)| doc);
        // Keep independent text edits eligible for conflict resolution.
        if let (Some(old), Some(new)) = (prior, next.as_ref())
            && old.parent_id == new.parent_id
            && old.child_requirement == new.child_requirement
            && old.prerequisites == new.prerequisites
            && old.superseded_by == new.superseded_by
            && old.lifecycle == new.lifecycle
            && old.blockers == new.blockers
        {
            return true;
        }
        retained.insert(*id, prior.cloned());
        deferred.insert(*id, next.take());
        false
    });
    written.len() != before
}

fn invalid_held_export(
    error: crate::storage::StoreError,
    held_documents: &BTreeMap<WorkId, Option<TaskDocument>>,
    profile: &ExportProfile,
    written: &BTreeMap<WorkId, Option<TaskDocument>>,
    include_memories: bool,
    data: Option<&DataWorktree>,
) -> anyhow::Error {
    let naming_removed = written
        .iter()
        .filter_map(|(id, document)| document.as_ref().map(|document| (*id, document)))
        .flat_map(|(id, document)| {
            let removed = |target: &WorkId| matches!(held_documents.get(target), Some(None));
            let parent = document
                .parent_id
                .filter(removed)
                .map(|target| format!("{} is under {}", id.0, target.0));
            let prerequisites = document
                .prerequisites
                .iter()
                .filter(move |target| removed(target))
                .map(move |target| format!("{} waits on {}", id.0, target.0));
            let replacement = document
                .superseded_by
                .filter(removed)
                .map(|target| format!("{} is replaced by {}", id.0, target.0));
            parent.into_iter().chain(prerequisites).chain(replacement)
        })
        .collect::<Vec<_>>();
    let export_flags = export_profile_flags(profile, include_memories, data);
    let generic = format!(
        "resolve the held tasks first, for example by releasing their claims and importing again, or apply their held edits here and write this host's version with `engram task-sync export DIRECTORY --rebuild{export_flags}`"
    );
    let remedy = if naming_removed.is_empty() {
        generic
    } else {
        format!(
            "a task this host changed names a task another host removed, whose removal every import holds again because this host worked on it ({}); run this export again with `--rebuild` added, which writes this host's version of that task back into the folder beside them, then commit and publish it. For any other inconsistency, {generic}",
            naming_removed.join("; ")
        )
    };
    TaskSyncRefusal::InvalidGraph
        .invalid(format!(
            "this export, together with the tasks the last import held, would publish an inconsistent task graph ({error}); {remedy}"
        ))
        .into()
}

// Pre-merge export must form a valid tree even if a locally retained
// task is missing from the Git parent. Keep edits that need a restoration
// owed for the normal post-merge export. Independent edits can still take
// part in the three-way merge.
fn defer_until_restored(
    written: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    old_tasks: &BTreeMap<WorkId, Option<(TaskDocument, u64)>>,
    held: &BTreeMap<WorkId, Option<TaskDocument>>,
    repo: &Path,
    project: &ProjectId,
    incoming: &str,
) -> Result<BTreeMap<WorkId, Option<TaskDocument>>> {
    let mut deferred = BTreeMap::new();
    // Follow dependencies through missing files. Existing tasks can stay
    // at their parent versions unless the resulting graph is invalid.
    let mut dependents = BTreeMap::<WorkId, Vec<WorkId>>::new();
    for doc in written.values().flatten() {
        for target in task_references(doc) {
            if matches!(held.get(&target), Some(None))
                || matches!(old_tasks.get(&target), Some(None))
            {
                dependents.entry(target).or_default().push(doc.id);
            }
        }
    }
    let mut restored = dependents
        .keys()
        .filter(|id| held.contains_key(*id))
        .copied()
        .collect::<Vec<_>>();
    let missing = task_sync::git::absent_task_ids(repo, project, incoming, &restored)?;
    restored.retain(|id| !missing.contains(id));
    while let Some(target) = restored.pop() {
        for id in dependents.remove(&target).unwrap_or_default() {
            if let Some(document) = written.remove(&id) {
                deferred.insert(id, document);
                restored.push(id);
            }
        }
    }
    Ok(deferred)
}

// Git needs the complete local edits for text and graph conflicts.
// Keep the private parent valid with the last agreed documents of
// its missing endpoints, never the peer's new graph or native held edits.
// They stay pending and are omitted from the scratch merge operand.
fn include_restoration_edits(
    store: &crate::storage::SqliteStore,
    repo: &Path,
    incoming: &str,
    plan: &mut FolderExportPlan,
    retained: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    deferred: BTreeMap<WorkId, Option<TaskDocument>>,
) -> Result<()> {
    for id in deferred.keys() {
        retained.remove(id);
    }
    let agreed = store.pending_export_dependencies(&plan.project, retained, &deferred)?;
    plan.changes.extend(deferred);
    let ids = agreed.keys().copied().collect::<Vec<_>>();
    let missing = task_sync::git::absent_task_ids(repo, &plan.project.project_id, incoming, &ids)?;
    for (id, doc) in agreed {
        // A still-absent task stays absent. The usual held-graph check
        // names the reference and gives the operator the recovery command.
        if !missing.contains(&id) {
            retained.insert(id, Some(doc.clone()));
            plan.changes.insert(id, Some(doc));
        }
    }
    Ok(())
}

fn withhold_targets_held_out_in_commit(
    retained: &BTreeMap<WorkId, Option<TaskDocument>>,
    selected: &BTreeMap<String, task_sync::memories::KeyHistory>,
    memories: &mut task_sync::memories::ExportOutcome,
) -> Result<()> {
    if retained.values().all(Option::is_some) {
        return Ok(());
    }
    let target_held_out = |history: &task_sync::memories::KeyHistory| {
        history
            .revisions
            .values()
            .find_map(|revision| match &revision.provenance.retiring_target {
                Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. })
                    if matches!(retained.get(work_id), Some(None)) =>
                {
                    Some(*work_id)
                }
                _ => None,
            })
    };
    if let Some((key, target)) = selected
        .iter()
        .find_map(|(key, history)| target_held_out(history).map(|target| (key, target)))
    {
        return Err(TaskSyncRefusal::RemovedPlanning
            .invalid(format!(
                "memory key {key} is already in the folder and retires with task {}, whose removal by another host the last import held, so the folder would publish the key without its target: decide that held removal first, as the import that held it names, then export memories again",
                target.0
            ))
            .into());
    }
    let withheld = memories
        .keys
        .iter()
        .filter(|(_, history)| target_held_out(history).is_some())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for key in withheld {
        memories.keys.remove(&key);
        memories.withheld.push(task_sync::memories::WithheldKey {
            key,
            reason: WITHHELD_TARGET.into(),
        });
    }
    Ok(())
}

/// The bytes the folder's task files hold on disk, as stored rather than as
/// re-encoded: what the readers' size limit counts.
///
/// # Errors
/// Refuses an unreadable folder and an irregular entry.
pub(super) fn stored_task_bytes(folder: &Path) -> Result<u64> {
    let tasks = folder.join("tasks");
    if !tasks.try_exists()? {
        return Ok(0);
    }
    let mut total = 0_u64;
    for entry in std::fs::read_dir(&tasks)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            let display = escape_display_path(&entry.file_name().to_string_lossy());
            return Err(TaskSyncRefusal::DestinationNotFile
                .invalid(format!(
                    "task folder entry must be an ordinary file: .engram/tasks/{display}; restore or replace the non-regular entry in .engram/tasks, commit the repair on the data branch if it is tracked, then retry import"
                ))
                .into());
        }
        total = total.saturating_add(meta.len());
    }
    Ok(total)
}

//! The ordinary folder imports and the folder head they record.
//!
//! An incremental import reads its changed task documents from a verified
//! Git delta between the folder head's source commit and the incoming one,
//! together with the tasks the last import held, read again at the incoming
//! commit. They are admitted per task, like a complete folder import: a task
//! that cannot take its change is held or refused by name while the others
//! apply. Both routes record the next folder head in the import's own
//! transaction, with the cut read there, so nothing committed between the
//! import and its head can be mistaken for part of the folder. Local changes
//! the import passed over stay recorded for the next export.

use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};

#[cfg(test)]
thread_local! {
    pub(crate) static DELTA_IMPORT_RECAPTURES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl crate::SqliteStore {
    pub(crate) fn reset_delta_import_recaptures() {
        DELTA_IMPORT_RECAPTURES.with(|c| c.set(0));
    }

    pub(crate) fn delta_import_recaptures() -> usize {
        DELTA_IMPORT_RECAPTURES.with(std::cell::Cell::get)
    }
}

use chrono::{DateTime, Utc};

use super::{
    baseline,
    closure::graph,
    folder_head::{self, FolderDisk, FolderHead, FolderHeadReason, FolderSource},
    origin, producing_origin, reconciliation, selected,
};
use crate::{
    ActorContext, ObjectId, ProjectId, WorkId,
    storage::{
        SqliteStore, StoreError, TaskSyncFolderApply, TaskSyncImportResult, TaskSyncTaskResult,
        TaskSyncTaskStatus,
    },
    task_sync::{
        TaskDocument, TaskGraphComponent, TaskSyncRefusal,
        folder_resolution::{
            ComparisonBudget, ComparisonLimit, TaskComparisonOutput, TaskTextOverlap,
        },
        inventory::InventoryRoot,
        progress::ExportProfile,
    },
};

/// One complete (enrolment or rebuild) folder import and the folder head it
/// records in the same transaction.
pub struct FolderCompleteApply<'a> {
    pub apply: TaskSyncFolderApply<'a>,
    pub idempotency_key: &'a str,
    /// The folder head this import replaces, compared and set.
    pub previous: Option<&'a ObjectId>,
    /// The commit the folder holds, when it is committed.
    pub commit: Option<String>,
    pub inventory_root: InventoryRoot,
    pub task_count: u64,
    /// The encoded bytes of the folder's task files.
    pub task_bytes: u64,
    pub rebuild: bool,
    /// The selected memory component, imported after the tasks in the same
    /// transaction, with its per-key options.
    pub memories: &'a BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    pub memory_options: &'a BTreeMap<String, crate::task_sync::memories::ImportOptions>,
}

/// What a folder import applied: its tasks, the head it recorded, and each
/// selected memory key's result, `memory_partial` when any key was not
/// applied.
#[derive(Debug)]
pub struct FolderImportApplied {
    pub result: TaskSyncImportResult,
    pub head: Option<FolderHead>,
    pub memories: Vec<crate::task_sync::memories::KeyImportResult>,
    pub memory_partial: bool,
}

/// One incremental folder import, read from a verified Git delta.
pub struct FolderDeltaApply<'a> {
    pub project: &'a ProjectId,
    pub actor: &'a ActorContext,
    pub profile: &'a ExportProfile,
    /// The folder head the delta was read against, compared and set.
    pub head: &'a ObjectId,
    /// The incoming commit with the root and count the delta derived for it.
    pub incoming: FolderSource,
    /// Every changed task path, with its incoming document or `None`.
    pub changes: &'a BTreeMap<WorkId, Option<TaskDocument>>,
    /// Tasks this host exported since its last import that the incoming
    /// commit holds exactly as this host wrote them: shared from now on, they
    /// join the baseline with these documents.
    pub shared: &'a BTreeMap<WorkId, TaskDocument>,
    /// The tasks whose files the last export wrote that no commit since its
    /// base holds, as when discarded before a commit.
    pub discarded: &'a BTreeSet<WorkId>,
    /// What this host last agreed for the tasks it exported since the last
    /// import, whatever the baseline, which exports leave where it was, still
    /// holds: the document a commit published from one of those exports, or,
    /// for a task whose last write was discarded, its bytes at the commit
    /// that write was written onto; `None` for a removal.
    pub written: &'a BTreeMap<WorkId, Option<TaskDocument>>,
    /// The selected memory component, imported after the tasks in the same
    /// transaction, with its per-key options.
    pub memories: &'a BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    pub memory_options: &'a BTreeMap<String, crate::task_sync::memories::ImportOptions>,
    pub dry_run: bool,
    pub now: DateTime<Utc>,
}

/// What an incremental folder import applied, and the head it recorded.
#[derive(Debug)]
pub struct FolderDeltaOutcome {
    pub result: TaskSyncImportResult,
    pub head: FolderHead,
    pub memories: Vec<crate::task_sync::memories::KeyImportResult>,
    pub memory_partial: bool,
}

impl SqliteStore {
    /// Apply one incremental folder import in one transaction.
    ///
    /// # Errors
    /// Refuses a moved or missing folder head, a head with no source commit,
    /// local planning changed since the head for a task the change touches
    /// (remedy: export and commit it first), and every admission refusal.
    pub fn apply_task_sync_folder_delta(
        &mut self,
        request: &FolderDeltaApply<'_>,
    ) -> Result<FolderDeltaOutcome, StoreError> {
        self.apply_task_sync_folder_delta_with_confirmation(
            request,
            None,
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
            || Ok(()),
        )
    }

    pub(crate) fn apply_task_sync_folder_delta_with_confirmation<E: From<StoreError>>(
        &mut self,
        request: &FolderDeltaApply<'_>,
        proof: Option<&super::folder_head::FolderExportConfirmation>,
        resolutions: &BTreeMap<WorkId, &TaskTextOverlap>,
        comparisons: Option<&mut TaskComparisonOutput>,
        uncertain_notes: &BTreeMap<WorkId, BTreeSet<ObjectId>>,
        check_tip: impl FnOnce() -> Result<(), E>,
    ) -> Result<FolderDeltaOutcome, E> {
        super::folder::validate_memory_selection(
            request.project,
            request.memories,
            request.memory_options,
        )?;
        let transaction = self.begin_work_mutation()?;
        let confirmed;
        let confirmed_request;
        let request = if let Some(proof) = proof {
            confirmed =
                super::incremental::confirm_folder_export_on(&transaction, proof, request.now)?;
            confirmed_request = FolderDeltaApply {
                head: &confirmed,
                incoming: request.incoming.clone(),
                ..*request
            };
            &confirmed_request
        } else {
            request
        };
        let mut outcome = origin::with_origin_scope(&transaction, || {
            apply_on(&transaction, request, resolutions, comparisons)
        })?;
        let admitted = baseline::entries(
            &transaction,
            request.project,
            uncertain_notes.keys().copied(),
        )?;
        let held_tasks: BTreeSet<WorkId> = outcome
            .result
            .tasks
            .iter()
            .filter(|result| result.status != TaskSyncTaskStatus::Applied)
            .map(|result| result.task)
            .collect();
        for (task, notes) in uncertain_notes {
            if held_tasks.contains(task)
                || !admitted
                    .get(task)
                    .and_then(|entry| entry.document.as_ref())
                    .is_some_and(|document| {
                        let present_ids: std::collections::HashSet<&ObjectId> =
                            document.notes.iter().map(|present| &present.id).collect();
                        notes.iter().all(|note| present_ids.contains(note))
                    })
            {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                    "unconfirmed local note appeared in Git for task {}; the task was held, so retry after its local hold is resolved",
                    task.0
                )).into());
            }
        }
        // Memories follow the tasks they may depend on, in the same
        // transaction and under the same dry-run rollback.
        (outcome.memories, outcome.memory_partial) = super::folder::import_memories_on(
            &transaction,
            request.project,
            request.actor,
            request.now,
            request.memories,
            request.memory_options,
            request.dry_run,
        )?;
        check_tip()?;
        if request.dry_run {
            // Dropping the transaction rolls every effect back.
            return Ok(outcome);
        }
        transaction.commit()?;
        Ok(outcome)
    }

    /// Apply one complete folder import and record its folder head in one
    /// transaction; none when the project still has no baseline, because
    /// nothing applied.
    ///
    /// # Errors
    /// Refuses a moved folder head and every refusal of the complete import.
    pub fn apply_task_sync_folder_complete(
        &mut self,
        request: FolderCompleteApply<'_>,
    ) -> Result<FolderImportApplied, StoreError> {
        self.apply_task_sync_folder_complete_checked(request, None, &BTreeMap::new(), false, || {
            Ok(())
        })
    }

    pub(crate) fn apply_task_sync_folder_complete_checked<E: From<StoreError>>(
        &mut self,
        request: FolderCompleteApply<'_>,
        confirmation: Option<&super::folder_head::FolderExportConfirmation>,
        uncertain_notes: &BTreeMap<WorkId, BTreeSet<ObjectId>>,
        dry_run: bool,
        check_tip: impl FnOnce() -> Result<(), E>,
    ) -> Result<FolderImportApplied, E> {
        super::folder::validate_memory_selection(
            request.apply.project,
            request.memories,
            request.memory_options,
        )?;
        let transaction = self.begin_work_mutation()?;
        let project = request.apply.project.clone();
        let profile = request.apply.profile.clone();
        let (actor, now) = (request.apply.actor, request.apply.now);
        // Admission needs the exact published membership to classify
        // removals and note withdrawals. Keep that proof provisional until
        // the first import actually enrols the host.
        let first_confirmation =
            confirmation.is_some() && baseline::head(&transaction, &project)?.is_none();
        if first_confirmation {
            transaction
                .execute_batch("SAVEPOINT first_folder_import")
                .map_err(StoreError::from)?;
        }
        let confirmed = confirmation
            .map(|proof| super::incremental::confirm_folder_export_on(&transaction, proof, now))
            .transpose()?;
        let previous = confirmed.as_ref().or(request.previous);
        // The head keeps the alias this host last exported under, never the
        // alias of the folder or basis an import read, which may be another
        // host's.
        let (carried, exported_alias) = match previous {
            Some(id) => {
                let (current, head) = folder_head::head_on(&transaction, &project, &profile)?
                    .ok_or_else(|| {
                        TaskSyncRefusal::BaselineHeadMoved.invalid(
                            "another export or import recorded the shared folder first; import again",
                        )
                    })?;
                if current != *id {
                    return Err(TaskSyncRefusal::BaselineHeadMoved.invalid(
                        "another export or import recorded the shared folder first; import again",
                    ).into());
                }
                (head.unexported, head.profile.origin_machine)
            }
            None => (BTreeSet::new(), None),
        };
        let incoming = request.apply.tree;
        let mut result = super::folder::apply_task_sync_folder_on(
            &transaction,
            request.apply,
            request.idempotency_key,
        )?;
        result.dry_run = dry_run;
        if first_confirmation {
            if !result.changed
                && result
                    .tasks
                    .iter()
                    .any(|task| task.status != TaskSyncTaskStatus::Applied)
            {
                transaction
                    .execute_batch("ROLLBACK TO first_folder_import")
                    .map_err(StoreError::from)?;
            } else {
                result.changed = true;
            }
            transaction
                .execute_batch("RELEASE first_folder_import")
                .map_err(StoreError::from)?;
        }
        let admitted = baseline::entries(&transaction, &project, uncertain_notes.keys().copied())?;
        let held_tasks: BTreeSet<WorkId> = result
            .tasks
            .iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .map(|task| task.task)
            .collect();
        for (task, notes) in uncertain_notes {
            if held_tasks.contains(task)
                || !admitted
                    .get(task)
                    .and_then(|entry| entry.document.as_ref())
                    .is_some_and(|document| {
                        let present_ids: std::collections::HashSet<&ObjectId> =
                            document.notes.iter().map(|present| &present.id).collect();
                        notes.iter().all(|note| present_ids.contains(note))
                    })
            {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                    "task {} has an unconfirmed published note that was not admitted; resolve its hold and retry the import", task.0
                )).into());
            }
        }
        // Memories follow the tasks they may depend on, in the same
        // transaction.
        let (memories, memory_partial) = super::folder::import_memories_on(
            &transaction,
            &project,
            actor,
            now,
            request.memories,
            request.memory_options,
            dry_run,
        )?;
        // A first import that applied nothing, every change held, records no
        // baseline, and an incremental import admits against one. It records
        // no head either: the next import is the same complete one.
        if super::baseline::head(&transaction, &project)?.is_none() {
            check_tip()?;
            if !dry_run {
                transaction.commit()?;
            }
            return Ok(FolderImportApplied {
                result,
                head: None,
                memories,
                memory_partial,
            });
        }
        let pending = super::incremental::planning_fingerprints(
            &transaction,
            &project,
            profile.include_notes,
            result
                .tasks
                .iter()
                .filter(|task| task.status != TaskSyncTaskStatus::Applied)
                .map(|task| task.task),
        )?;
        // A local task the folder leaves out or holds differently, such as one
        // the import retained as this host's own, stays owed to the next
        // export although the cut moves past it. The complete route reads
        // every task anyway.
        let folder = incoming
            .tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<BTreeMap<_, _>>();
        let mut unexported = carried;
        for task in super::folder::folder_export_on(&transaction, &project, &profile)?
            .tree
            .tasks
        {
            if !pending.contains_key(&task.id)
                && folder.get(&task.id).is_none_or(|shared| **shared != task)
            {
                unexported.insert(task.id);
            }
        }
        // Read inside this transaction: nothing committed after the import
        // can fall inside the cut the head records.
        let cut = producing_origin::cut_on(&transaction, &project)?;
        let next = FolderHead {
            project_id: project,
            profile: ExportProfile {
                origin_machine: exported_alias,
                ..profile
            },
            previous: previous.cloned(),
            reason: if request.rebuild {
                FolderHeadReason::Rebuild
            } else {
                FolderHeadReason::Import
            },
            cut,
            inventory_root: request.inventory_root,
            task_count: request.task_count,
            task_bytes: request.task_bytes,
            source: request.commit.clone().map(|commit| FolderSource {
                commit,
                inventory_root: request.inventory_root,
                task_count: request.task_count,
                task_bytes: request.task_bytes,
            }),
            disk: request
                .commit
                .map_or(FolderDisk::Unbound, |commit| FolderDisk::Committed {
                    commit,
                }),
            pending,
            unexported,
            // The complete folder was read; nothing earlier is owed a reread.
            exported: BTreeMap::new(),
            rewritten: false,
        };
        folder_head::append_on(&transaction, &next)?;
        check_tip()?;
        if !dry_run {
            transaction.commit()?;
        }
        Ok(FolderImportApplied {
            result,
            head: (!dry_run).then_some(next),
            memories,
            memory_partial,
        })
    }
}

fn apply_on(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    resolutions: &BTreeMap<WorkId, &TaskTextOverlap>,
    mut comparisons: Option<&mut TaskComparisonOutput>,
) -> Result<FolderDeltaOutcome, StoreError> {
    let project = request.project;
    let (id, head) = folder_head::head_on(transaction, project, request.profile)?.ok_or_else(|| {
        TaskSyncRefusal::IncrementalBasisUnavailable.invalid(
            "no recorded folder head; enrol with `engram task-sync import --basis` or `--empty-basis` first",
        )
    })?;
    if id != *request.head {
        return Err(TaskSyncRefusal::BaselineHeadMoved
            .invalid("another export or import recorded the shared folder first; import again"));
    }
    let source = folder_head::import_basis_on(transaction, &head)?.ok_or_else(|| {
        TaskSyncRefusal::IncrementalBasisUnavailable.invalid(
            "the folder head records no imported commit yet: commit the folder, then import it completely once with `engram task-sync import --rebuild --basis OWN_EXPORT/project.json`",
        )
    })?;
    let cut = producing_origin::cut_on(transaction, project)?;
    super::incremental::require_continuous(transaction, project, &head.cut, cut.position)?;
    // Every local change not yet in the folder: those since the head, and
    // those an earlier import passed over.
    let mut local = super::super::feed_tasks::changed_between(
        transaction,
        project,
        head.cut.position,
        cut.position,
    )?;
    local.extend(head.unexported.iter().copied());
    // The files the last export wrote reach the folder only through a commit.
    // One that no commit since holds, as when discarded, stays owed to the
    // next export; a change the commit makes to it meets that local change
    // like any other. One a commit holds was published, even when a later
    // commit changed it again.
    if matches!(head.disk, FolderDisk::Written { .. }) {
        local.extend(request.discarded.iter().copied());
    }
    // A held task whose governing planning is still what it was when held
    // changed nothing that conflicts here: its claim, release or note of this
    // host's own only adds to it. Such a change stays owed to the export once
    // the hold resolves, and never refuses the import.
    let changed_held = super::incremental::held_changed(
        transaction,
        project,
        request.profile.include_notes,
        &head.pending,
        local.iter().copied(),
    )?;
    let mut changes = request.changes.clone();
    let mut set_aside = Vec::new();
    let mut comparison_budget = ComparisonBudget::default();
    let inline_comparisons = comparisons.is_none();
    let comparison_basis = baseline::entries(
        transaction,
        project,
        changed_held
            .iter()
            .chain(resolutions.keys())
            .copied()
            .collect::<BTreeSet<_>>(),
    )?;
    let mut selected_resolutions = BTreeSet::new();
    for (&task, expected) in resolutions {
        let entry = comparison_basis.get(&task);
        let current = comparison_document(transaction, &head.profile, task, entry)?;
        // A plain import can have recorded this commit without selecting this
        // task. Leave a repeat alone only if its selected document is already
        // in the baseline and the governing planning reflects it. A retired
        // baseline member can still have its local history and disposal row.
        if source.commit == request.incoming.commit
            && !head.pending.contains_key(&task)
            && let Some(final_document) = changes.get(&task)
            && entry.is_some_and(|entry| entry.document == *final_document)
            && (final_document.is_none()
                || governing_equal(current.as_ref(), final_document.as_ref()))
        {
            changes.remove(&task);
            continue;
        }
        let base = request.written.get(&task).map_or_else(
            || entry.and_then(|entry| entry.document.as_ref()),
            Option::as_ref,
        );
        if expected.base.as_ref() != base
            || expected.local != current
            || !local.contains(&task)
            || !changes.contains_key(&task)
            || !real_overlap(base, current.as_ref(), expected.incoming.as_ref())
        {
            return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                "compared task text for {} no longer matches this import; keep the committed resolution and compare the current operands again",
                task.0
            )));
        }
        selected_resolutions.insert(task);
    }
    if !resolutions.is_empty()
        && source == request.incoming
        && changes.is_empty()
        && head.pending.is_empty()
        && head.exported.is_empty()
        && !matches!(head.disk, FolderDisk::Written { .. })
        && request.shared.is_empty()
        && request.memories.is_empty()
        && request.memory_options.is_empty()
    {
        return Ok(FolderDeltaOutcome {
            result: TaskSyncImportResult {
                task_count: usize::try_from(source.task_count).unwrap_or(usize::MAX),
                changed: false,
                dry_run: request.dry_run,
                tasks: Vec::new(),
            },
            head,
            memories: Vec::new(),
            memory_partial: false,
        });
    }
    // A held task changed here too conflicts with the other host's bytes. It
    // stays held with its fingerprint at hold time and owed to the export,
    // which names how to resolve it; the rest of the import goes ahead.
    for &task in &changed_held {
        if resolutions.contains_key(&task) {
            continue;
        }
        let incoming = changes.remove(&task).flatten();
        let base = request.written.get(&task).map_or_else(
            || {
                comparison_basis
                    .get(&task)
                    .and_then(|entry| entry.document.as_ref())
            },
            Option::as_ref,
        );
        let current = comparison_document(
            transaction,
            &head.profile,
            task,
            comparison_basis.get(&task),
        )?;
        let mut detail =
            "this host changed the task's planning while another host's edit was held: apply the held edits to this host's planning first, because `engram task-sync export --rebuild` writes this host's version over the held one and any held edit not applied here is lost".to_owned();
        if real_overlap(base, current.as_ref(), incoming.as_ref()) {
            let overlap = TaskTextOverlap {
                task,
                incoming_commit: request.incoming.commit.clone(),
                base: base.cloned(),
                local: current,
                incoming,
            };
            match retain_comparison(&mut comparison_budget, &overlap, inline_comparisons)? {
                Some(limit) => detail.push_str(&limit),
                None => {
                    detail.push_str(&overlap_detail(vec![overlap], comparisons.as_deref_mut())?);
                }
            }
        }
        set_aside.push(TaskSyncTaskResult {
            task,
            status: TaskSyncTaskStatus::Held,
            reason: Some("local_planning_changed".into()),
            detail: Some(detail),
        });
    }
    let previous = baseline::entries(transaction, project, changes.keys().copied())?;
    let published = head
        .exported
        .keys()
        .copied()
        .filter(|id| {
            !request.discarded.contains(id) || request.written.get(id).is_some_and(Option::is_some)
        })
        .collect::<BTreeSet<_>>();
    let mut unpublished = Vec::new();
    let mut collisions = Vec::new();
    for (task, document) in changes.clone() {
        if let Some(entry) = previous.get(&task) {
            // The baseline already holds this task as removed, so removing it
            // again changes nothing, as when another host's file returned a
            // retired task, its addition was refused and held, and that file
            // left the folder again: nothing to remove, and nothing held.
            if document.is_none() && entry.document.is_none() {
                changes.remove(&task);
            }
            continue;
        }
        let owner = connection_project(transaction, task)?;
        match (document, owner) {
            // The other host removed a task this host never applied, such as
            // a held addition: nothing here to remove, and nothing held.
            (None, None) => {
                changes.remove(&task);
            }
            // Nor is there anything to remove of a task another project
            // holds, such as an addition refused for its id.
            (None, Some(owner)) if owner != project.0 => {
                changes.remove(&task);
            }
            // A task of this host's that neither the baseline nor an export
            // since the last import shares was never published from here, as
            // when its only folder file was a discarded loose edit: it stays
            // this host's own, owed to the next export.
            (None, Some(_)) if !published.contains(&task) => {
                changes.remove(&task);
                unpublished.push(task);
            }
            // An addition whose id another project already holds.
            (Some(_), Some(owner)) if owner != project.0 => {
                collisions.push((task, owner));
            }
            _ => {}
        }
    }
    // So does a task whose parent, prerequisite or replacement is such a
    // task, as a task the last import held beside one: its link would seed
    // another project's task into this project's graph.
    let mut links = Vec::new();
    for (task, document) in &changes {
        let Some(document) = document else {
            continue;
        };
        for (_, target) in graph::document_edges(document) {
            if changes.contains_key(&target)
                || collisions.iter().any(|(colliding, _)| *colliding == target)
            {
                continue;
            }
            if let Some(owner) = connection_project(transaction, target)?
                && owner != project.0
            {
                links.push((*task, target, owner));
            }
        }
    }
    // Such a task means the folder carries another project's task, as when it
    // was bound to the wrong project. A task the last import held is read
    // again at every import, so this holds until the folder no longer carries
    // it: the incremental route takes none of the folder meanwhile, before
    // anything is written, and names both exits.
    if !collisions.is_empty() || !links.is_empty() {
        let names = collisions
            .iter()
            .map(|(task, owner)| format!("{} (held by project {owner})", task.0))
            .chain(links.iter().map(|(task, target, owner)| {
                format!(
                    "{}, which names {} (held by project {owner})",
                    task.0, target.0
                )
            }))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(TaskSyncRefusal::IdCollision.invalid(format!(
            "the folder at the incoming commit holds {names}: a task whose id another project in this store already holds, or one that names such a task, so the incremental import takes none of the folder and nothing was imported. Remove those tasks, and every task that names them, from the folder and commit; until then, import with `engram task-sync import --rebuild --basis OWN_EXPORT/project.json`, whose complete import refuses each such task by name, holds the tasks that depend on it and applies the rest"
        )));
    }
    let mut seeds = changes.keys().copied().collect::<BTreeSet<_>>();
    for document in changes.values().flatten() {
        seeds.extend(
            graph::document_edges(document)
                .into_iter()
                .map(|(_, target)| target),
        );
    }
    // What this host published since the last import is what it last agreed
    // with the folder, so the baseline takes it first, as this host wrote it,
    // also for a task it already holds at older bytes: every task this host
    // published, whatever the incoming commit made of it since, and every one
    // that commit holds as this host wrote it. Admission then judges against
    // this host's last published folder, a whole graph, never a mixture of
    // those documents with older ones: another host's change of such a task
    // is judged against what this host published, one that links to such a
    // task, such as a new child of it, finds it, and every later import
    // compares this host's planning with what it published. A task the last
    // import held keeps the baseline it was held at.
    let published_documents = request
        .written
        .iter()
        .filter_map(|(id, document)| document.as_ref().map(|document| (*id, document)))
        .chain(request.shared.iter().map(|(id, document)| (*id, document)))
        .filter(|(id, _)| !head.pending.contains_key(id))
        .collect::<BTreeMap<_, _>>();
    let shared_known =
        baseline::entries(transaction, project, published_documents.keys().copied())?;
    let mut joining_shared = published_documents
        .into_iter()
        .filter(|(id, document)| {
            shared_known
                .get(id)
                .is_none_or(|entry| entry.document.as_ref() != Some(*document))
        })
        .map(|(id, document)| (id, Some(document.clone())))
        .collect::<BTreeMap<_, _>>();
    // A document whose parent or other link still names a task neither the
    // baseline nor this join holds would leave the baseline with a dangling
    // link: it joins with the recorded changes after admission, which bring
    // that task in.
    let mut deferred_shared = BTreeMap::new();
    loop {
        let linked = joining_shared
            .values()
            .flatten()
            .flat_map(graph::document_edges)
            .map(|(_, target)| target)
            .filter(|target| !joining_shared.contains_key(target))
            .collect::<BTreeSet<_>>();
        let present = baseline::entries(transaction, project, linked.iter().copied())?;
        let dangling = joining_shared
            .iter()
            .filter(|(_, document)| {
                document.as_ref().is_some_and(|document| {
                    graph::document_edges(document)
                        .into_iter()
                        .any(|(_, target)| {
                            !joining_shared.contains_key(&target)
                                && present
                                    .get(&target)
                                    .is_none_or(|entry| entry.document.is_none())
                        })
                })
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        if dangling.is_empty() {
            break;
        }
        for id in dangling {
            if let Some(document) = joining_shared.remove(&id) {
                deferred_shared.insert(id, document);
            }
        }
    }
    let already_joined = joining_shared.clone();
    if !joining_shared.is_empty() {
        let recorded = baseline::head(transaction, project)?.map(|head| head.record);
        let advanced = joining_shared.keys().copied().collect::<Vec<_>>();
        baseline::append_retiring(
            transaction,
            project,
            recorded,
            joining_shared,
            BTreeSet::new(),
            None,
            request.profile,
            request.now,
        )?;
        reconciliation::advance_on(transaction, project, advanced, &shared_known)?;
    }
    // A held task is decided again by its own rules, never as divergence:
    // one whose planning changed here is set aside above.
    let mut refusing = local
        .iter()
        .filter(|id| !head.pending.contains_key(*id) && !resolutions.contains_key(*id))
        .copied()
        .collect::<BTreeSet<_>>();
    // Only a change to what governs a task diverges. A task the feed names for
    // a claim, its renewal or release, or a note of this host's own still
    // governs as this host last agreed, and so never refuses; nor does one
    // whose incoming change, as in a strict delta, leaves its governing
    // fields as this host holds them and only adds shared notes or activity.
    // What this host last agreed is what it published since the last import,
    // when it did, and the baseline otherwise.
    let baseline_agreed = baseline::entries(transaction, project, refusing.iter().copied())?;
    let mut overlaps = BTreeMap::new();
    let mut withheld_comparisons = BTreeMap::new();
    for id in refusing.clone() {
        let entry = baseline_agreed.get(&id);
        // A retired task retains its native history but has no local
        // exchange document. Ordinary addition admission owns its old ID.
        if entry.is_some_and(|entry| entry.document.is_none()) {
            refusing.remove(&id);
            continue;
        }
        let agreed = match request.written.get(&id) {
            Some(written) => written.as_ref(),
            None => entry.and_then(|entry| entry.document.as_ref()),
        };
        let incoming = changes.get(&id).and_then(Option::as_ref);
        if agreed.is_none() && incoming.is_none() {
            continue;
        }
        let current = comparison_document(transaction, &head.profile, id, entry)?;
        if current.as_ref().is_some_and(|current| {
            agreed
                .into_iter()
                .chain(incoming)
                .any(|document| crate::task_sync::shared::governing_equal(document, current))
        }) {
            refusing.remove(&id);
        } else if changes.contains_key(&id) && real_overlap(agreed, current.as_ref(), incoming) {
            let overlap = TaskTextOverlap {
                task: id,
                incoming_commit: request.incoming.commit.clone(),
                base: agreed.cloned(),
                local: current,
                incoming: incoming.cloned(),
            };
            match retain_comparison(&mut comparison_budget, &overlap, inline_comparisons)? {
                Some(limit) => {
                    withheld_comparisons.insert(id, limit);
                }
                None => {
                    overlaps.insert(id, overlap);
                }
            }
        }
    }
    // A task the last import held is read again at every import, whether or
    // not the incoming commit changed it. Beside this host's unpublished
    // planning it stays held, and the rest of the import goes ahead.
    if !refusing.is_empty()
        && hold_back_beside_unpublished(
            transaction,
            request,
            &head,
            &published,
            &refusing,
            &mut changes,
            &mut set_aside,
        )?
    {
        seeds = changes.keys().copied().collect();
        for document in changes.values().flatten() {
            seeds.extend(
                graph::document_edges(document)
                    .into_iter()
                    .map(|(_, target)| target),
            );
        }
    }
    let exit = |commit: Option<&str>| {
        format!(
            ". If the data branch already holds another host's commits merged on top, {}",
            crate::task_sync::data_worktree::set_aside_exit(commit)
        )
    };
    let committed = match &head.disk {
        FolderDisk::Committed { commit } => Some(commit.as_str()),
        FolderDisk::Written { .. } | FolderDisk::Unbound => None,
    };
    // The commit the last export was written onto, when that export never
    // reached a commit: its task files are this host's last known state.
    let written_onto = match &head.disk {
        FolderDisk::Written { from, .. } => Some(from.commit.as_str()),
        FolderDisk::Committed { .. } | FolderDisk::Unbound => None,
    };
    let (_, application) = selected::admit_on(
        transaction,
        project,
        request.profile,
        request.actor,
        &changes,
        seeds,
        // A task this host exported is shared even before any import put it
        // in the baseline, so another host may remove it.
        &published,
        |read| {
            let touched = read.intersection(&refusing).copied().collect::<Vec<_>>();
            if touched.is_empty() {
                return Ok(());
            }
            let names = touched
                .iter()
                .map(|id| id.0.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let overlaps = touched
                .iter()
                .filter_map(|id| overlaps.remove(id))
                .collect::<Vec<_>>();
            let mut comparison = overlap_detail(overlaps, comparisons)?;
            if let Some(limit) = touched.iter().find_map(|id| withheld_comparisons.get(id)) {
                comparison.insert_str(0, limit);
            }
            // Edits an export wrote and a commit never took: another host
            // changed these tasks after the commit that export was written
            // onto, so setting that host's changes aside restores exactly it.
            // A task touched only through a changed neighbour meets no change
            // of its own, so that wording does not fit it.
            if let Some(from) = written_onto
                && touched
                    .iter()
                    .all(|id| request.discarded.contains(id) && changes.contains_key(id))
            {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                    "another host changed {names} after {from}, the commit this host's discarded export of them was written onto, while that edit is still owed here: nothing is overwritten. To keep both sides, set the other host's task changes aside without moving the branch back: in the data worktree run `git restore --source={from} --staged --worktree -- .engram/tasks` and commit that; import, which owes the discarded edit again; export and commit; then `git revert --no-edit` the set-aside commit, resolving the conflict on {names} as an agent merge and committing it, and import{comparison}"
                )));
            }
            Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                "local planning of {names} changed since the last export or import; export and commit it, then import again{}{comparison}",
                exit(committed)
            )))
        },
        request.now,
        true,
    )?;
    let unapplied = application
        .tasks
        .iter()
        .filter(|task| task.status != TaskSyncTaskStatus::Applied)
        .map(|task| task.task)
        .collect::<BTreeSet<_>>();
    for task in selected_resolutions {
        if !changes.contains_key(&task) || unapplied.contains(&task) {
            let detail = application
                .tasks
                .iter()
                .chain(&set_aside)
                .find(|result| result.task == task)
                .and_then(|result| result.detail.as_deref())
                .unwrap_or("the task is outside the admitted changes");
            return Err(TaskSyncRefusal::ImportConflict.invalid(format!(
                "selected task resolution for {} could not apply: {detail}. The import was rolled back; retry the same committed resolution when admission permits it",
                task.0
            )));
        }
    }
    let mut pending = super::incremental::planning_fingerprints(
        transaction,
        project,
        request.profile.include_notes,
        unapplied.iter().copied(),
    )?;
    // A task set aside on retry keeps its fingerprint from the original hold.
    pending.extend(
        set_aside
            .iter()
            .map(|row| (row.task, head.pending.get(&row.task).cloned().flatten())),
    );
    let applied = changes
        .iter()
        .filter(|(id, _)| !unapplied.contains(id))
        .map(|(id, document)| (*id, document.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut tasks = application.tasks;
    tasks.extend(set_aside);
    // A task this host exported is shared once a commit carries it, so this
    // import records it in the baseline, and every later import decides its
    // changes and its removal as a member's: one the incoming commit holds as
    // this host wrote it joins with that document, and one whose incoming
    // change or removal admission held or refused joins with this host's
    // document, held. The exported set clears with this import, so a task left
    // out here would read as never published to every later one. An admitted
    // removal of one retires it, so no later export, rebuild included,
    // publishes it again.
    let mut recorded_changes = applied.clone();
    let held_published = unapplied
        .iter()
        .filter(|id| published.contains(*id) && changes.contains_key(*id))
        .copied()
        .collect::<BTreeSet<_>>();
    let removed = applied
        .iter()
        .filter(|(_, document)| document.is_none())
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let known = baseline::entries(
        transaction,
        project,
        held_published.iter().chain(&removed).copied(),
    )?;
    let joining = held_published
        .into_iter()
        .filter(|id| !known.contains_key(id))
        .collect::<BTreeSet<_>>();
    if !joining.is_empty() {
        let captured = super::capture::capture_on(transaction, project, request.profile, joining)?;
        for (id, task) in captured.documents {
            if let crate::task_sync::CapturedTask::Present(document) = task {
                recorded_changes.insert(id, Some(*document));
            }
        }
    }
    // The shared documents held back above join now, beside the tasks they
    // name; an incoming change admission applied to one wins.
    recorded_changes.extend(
        deferred_shared
            .into_iter()
            .filter(|(id, _)| !applied.contains_key(id)),
    );
    // A change admission applied as this host published it is in the
    // baseline already.
    recorded_changes.retain(|id, document| already_joined.get(id) != Some(&*document));
    if !recorded_changes.is_empty() {
        let retired_unshared = removed
            .into_iter()
            .filter(|id| !known.contains_key(id))
            .collect();
        // What each task's baseline holds now, after the join before
        // admission, so that an imported head advances to this record even
        // when it returns a task to the bytes it held before that join.
        let prior = baseline::entries(transaction, project, recorded_changes.keys().copied())?;
        let recorded = baseline::head(transaction, project)?.map(|head| head.record);
        let advanced = recorded_changes.keys().copied().collect::<Vec<_>>();
        baseline::append_retiring(
            transaction,
            project,
            recorded,
            recorded_changes,
            retired_unshared,
            None,
            request.profile,
            request.now,
        )?;
        reconciliation::advance_on(transaction, project, advanced, &prior)?;
    }
    for task in applied.values().filter_map(Option::as_ref) {
        super::reported::refresh_restored_completion_on(
            transaction,
            task,
            request.actor,
            request.now,
        )?;
    }
    // A removal of a task this host never published left it its own.
    local.extend(unpublished);
    // Admission can advance a locally owned native activity episode while
    // applying a peer's older echo, or carry unshared native notes (including
    // non-gate restored evidence). Gate recapture strictly on local ownership
    // (`work_claims`) or native note sources (`work_run_evidence`,
    // `work_observations`, non-gate `work_restored_evidence`) so unchanged peer
    // activity notices on never-claimed tasks never replay full event history.
    let mut present = BTreeSet::new();
    let mut claim_exists =
        transaction.prepare_cached("SELECT EXISTS(SELECT 1 FROM work_claims WHERE work_id=?1)")?;
    let mut run_ev_exists = transaction
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM work_run_evidence WHERE work_id=?1)")?;
    let mut obs_exists = transaction
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM work_observations WHERE work_id=?1)")?;
    let mut restored_ev_exists = transaction.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM work_restored_evidence WHERE work_id=?1 AND gate_name IS NULL)",
    )?;
    for (&id, document) in &applied {
        if document.is_none() {
            continue;
        }
        let id_str = id.0.to_string();
        let has_local_activity =
            claim_exists.query_row([id_str.as_str()], |row| row.get::<_, bool>(0))?;
        let has_native_notes = request.profile.include_notes
            && (run_ev_exists.query_row([id_str.as_str()], |row| row.get::<_, bool>(0))?
                || obs_exists.query_row([id_str.as_str()], |row| row.get::<_, bool>(0))?
                || restored_ev_exists.query_row([id_str.as_str()], |row| row.get::<_, bool>(0))?);
        if has_local_activity || has_native_notes {
            present.insert(id);
        }
    }
    if !present.is_empty() {
        #[cfg(test)]
        DELTA_IMPORT_RECAPTURES.with(|count| count.set(count.get().saturating_add(present.len())));
        let outgoing = super::capture::capture_on(transaction, project, request.profile, present)?;
        for (id, captured) in outgoing.documents {
            if let crate::task_sync::CapturedTask::Present(document) = captured
                && applied.get(&id).and_then(Option::as_ref) != Some(document.as_ref())
            {
                local.insert(id);
            }
        }
    }
    let after = producing_origin::cut_on(transaction, project)?;
    let next = FolderHead {
        project_id: project.clone(),
        // As in the complete import, the head keeps the alias this host last
        // exported under, whatever alias the import rendered with.
        profile: ExportProfile {
            origin_machine: head.profile.origin_machine.clone(),
            ..request.profile.clone()
        },
        previous: Some(id),
        reason: FolderHeadReason::Import,
        cut: after,
        // The folder on disk is the incoming commit, held tasks included:
        // the next import reads them again at its own incoming commit.
        inventory_root: request.incoming.inventory_root,
        task_count: request.incoming.task_count,
        task_bytes: request.incoming.task_bytes,
        source: Some(request.incoming.clone()),
        disk: FolderDisk::Committed {
            commit: request.incoming.commit.clone(),
        },
        pending,
        // The cut moves past the local changes this import did not touch;
        // they stay owed to the next export.
        unexported: local,
        // This import read every task the earlier exports wrote again.
        exported: BTreeMap::new(),
        // A rewritten folder is never imported incrementally.
        rewritten: false,
    };
    folder_head::append_on(transaction, &next)?;
    Ok(FolderDeltaOutcome {
        result: TaskSyncImportResult {
            task_count: usize::try_from(request.incoming.task_count).unwrap_or(usize::MAX),
            changed: !applied.is_empty(),
            dry_run: request.dry_run,
            tasks,
        },
        head: next,
        memories: Vec::new(),
        memory_partial: false,
    })
}

fn comparison_document(
    transaction: &rusqlite::Transaction<'_>,
    profile: &ExportProfile,
    task: WorkId,
    baseline: Option<&baseline::BaselineEntry>,
) -> Result<Option<TaskDocument>, StoreError> {
    if baseline.is_some_and(|entry| entry.document.is_none()) {
        return Ok(None);
    }
    let item = match super::super::query::load_work_item(transaction, task) {
        Ok(item) => item,
        Err(StoreError::WorkNotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    // Use the recorded local alias only. Without one, unshared native
    // notes stay local until the host exports them under its own alias.
    let (document, _) = super::capture::capture_document_on(
        transaction,
        item,
        profile.include_notes,
        profile.origin_machine.as_deref(),
        true,
        &mut crate::task_sync::notes::NoteOmissions::default(),
        &mut crate::task_sync::notes::NoteOmissions::default(),
    )?;
    Ok(Some(document))
}

fn governing_equal(left: Option<&TaskDocument>, right: Option<&TaskDocument>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => crate::task_sync::shared::governing_equal(left, right),
        _ => left.is_none() && right.is_none(),
    }
}

fn real_overlap(
    base: Option<&TaskDocument>,
    current: Option<&TaskDocument>,
    incoming: Option<&TaskDocument>,
) -> bool {
    !governing_equal(base, current)
        && !governing_equal(base, incoming)
        && !governing_equal(current, incoming)
}

fn overlap_detail(
    overlaps: Vec<TaskTextOverlap>,
    comparisons: Option<&mut TaskComparisonOutput>,
) -> Result<String, StoreError> {
    use crate::task_sync::folder_resolution::terminal_json;

    if overlaps.is_empty() {
        return Ok(String::new());
    }
    let rendered = if let Some(output) = comparisons {
        output.record(overlaps).map(|()| None)
    } else {
        terminal_json(&overlaps).map(Some)
    };
    match rendered {
        Ok(Some(escaped)) => Ok(format!(
            ". To resolve the compared task text, commit the selected final text and import it with --task-resolution. task_text_overlaps={escaped}"
        )),
        Ok(None) => Ok(
            ". Resolve the compared files with Git, then give the generated comparison and exact resolved commit to --task-resolution".into()
        ),
        Err(error) if error.is::<ComparisonLimit>() => Ok(comparison_limit_detail(&error)),
        Err(error) => Err(crate::task_sync::invalid(error.to_string())),
    }
}

fn retain_comparison(
    budget: &mut ComparisonBudget,
    overlap: &TaskTextOverlap,
    inline: bool,
) -> Result<Option<String>, StoreError> {
    match budget.charge(overlap, inline) {
        Ok(()) => Ok(None),
        Err(error) if error.is::<ComparisonLimit>() => Ok(Some(comparison_limit_detail(&error))),
        Err(error) => Err(crate::task_sync::invalid(error.to_string())),
    }
}

fn comparison_limit_detail(error: &anyhow::Error) -> String {
    format!(
        ". The comparison exceeds its output limit: {error}. Preserve both edits and use the ordinary set-aside and Git resolution workflow"
    )
}

/// Hold back the tasks the last import held whose retry meets this host's
/// unpublished planning in what admission reads for them: their component in
/// this host's planning, or in the graph the last import recorded. Mixing
/// that planning in would refuse the whole import, so they stay held as they
/// were and the rest goes ahead; so does another held task that names one of
/// them. Only tasks the last import held are held back, never a change this
/// host has not held, so no local planning is ever passed over. When what
/// remains would not form a valid graph without them, nothing is held back
/// and the import refuses as before. Their next retry follows the export of
/// that planning. Returns whether anything was held back.
fn hold_back_beside_unpublished(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    head: &FolderHead,
    published: &BTreeSet<WorkId>,
    refusing: &BTreeSet<WorkId>,
    changes: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    set_aside: &mut Vec<TaskSyncTaskResult>,
) -> Result<bool, StoreError> {
    let project = request.project;
    let retried = changes
        .keys()
        .filter(|id| head.pending.contains_key(*id))
        .copied()
        .collect::<Vec<_>>();
    // Whether a task's component, in this host's planning or in the graph the
    // last import recorded, meets that planning. A component is closed, so
    // one capture answers for every task it holds.
    let mut native_paths = UnpublishedPaths::default();
    let mut recorded_paths = UnpublishedPaths::default();
    let mut held_back = BTreeMap::new();
    let mut naming = BTreeMap::<WorkId, Vec<(WorkId, &'static str)>>::new();
    for &task in &retried {
        let mut reach = BTreeMap::from([(task, None)]);
        if let Some(Some(document)) = changes.get(&task) {
            for (relation, target) in graph::document_edges(document) {
                reach.entry(target).or_insert(Some(relation));
                naming.entry(target).or_default().push((task, relation));
            }
        }
        // Prefer a path in the task's existing graph before traversing one
        // of the incoming document's edges.
        reach.remove(&task);
        for (seed, incoming_edge) in std::iter::once((task, None)).chain(reach) {
            if !native_paths.captured.contains(&seed) {
                let component = super::closure::native::capture_on(
                    transaction,
                    project,
                    request.profile,
                    BTreeSet::from([seed]),
                )?;
                native_paths.record(&component, refusing, RouteView::Local);
            }
            if !recorded_paths.captured.contains(&seed) {
                let component = super::closure::component::capture(
                    transaction,
                    project,
                    crate::task_sync::TaskSyncGraphView::Baseline,
                    BTreeSet::from([seed]),
                )?;
                recorded_paths.record(&component, refusing, RouteView::Baseline);
            }
            if let Entry::Vacant(entry) = held_back.entry(task)
                && let Some((route, view)) = native_paths
                    .toward_unpublished
                    .get(&seed)
                    .map(|route| (*route, RouteView::Local))
                    .or_else(|| {
                        recorded_paths
                            .toward_unpublished
                            .get(&seed)
                            .map(|route| (*route, RouteView::Baseline))
                    })
            {
                entry.insert(match incoming_edge {
                    Some(relation) => {
                        UnpublishedRoute::incoming(seed, relation, view, route.blocker)
                    }
                    None => route,
                });
            }
        }
    }
    // Another held task that names a held-back one is held back with it.
    let mut pending_names = held_back.keys().copied().collect::<Vec<_>>();
    while let Some(target) = pending_names.pop() {
        let blocker = held_back[&target].blocker;
        for &(task, relation) in naming.get(&target).into_iter().flatten() {
            if let Entry::Vacant(entry) = held_back.entry(task) {
                entry.insert(UnpublishedRoute::incoming(
                    target,
                    relation,
                    RouteView::Incoming,
                    blocker,
                ));
                pending_names.push(task);
            }
        }
    }
    if held_back.is_empty() {
        return Ok(false);
    }
    let remaining = changes
        .iter()
        .filter(|(id, _)| !held_back.contains_key(*id))
        .map(|(id, document)| (*id, document.clone()))
        .collect::<BTreeMap<_, _>>();
    // Admission validates the graph the remaining changes leave first.
    if super::closure::overlay::capture_published_on(transaction, project, &remaining, published)
        .is_err()
    {
        return Ok(false);
    }
    *changes = remaining;
    for (&task, route) in &held_back {
        let path = route.describe(task, &held_back, &native_paths, &recorded_paths);
        set_aside.push(TaskSyncTaskResult {
            task,
            status: TaskSyncTaskStatus::Held,
            reason: Some("local_planning_unpublished".into()),
            detail: Some(format!(
                "this task depends on unpublished local planning along {path}. Export and commit that planning, then import again to retry this held task"
            )),
        });
    }
    Ok(true)
}

#[derive(Clone, Copy)]
struct UnpublishedHop {
    next: WorkId,
    relation: &'static str,
    forward: bool,
}

#[derive(Clone, Copy)]
enum RouteView {
    Incoming,
    Local,
    Baseline,
}

impl RouteView {
    fn name(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Local => "local",
            Self::Baseline => "baseline",
        }
    }
}

#[derive(Clone, Copy)]
struct RouteStep {
    hop: UnpublishedHop,
    view: RouteView,
    next_view: RouteView,
}

#[derive(Clone, Copy)]
struct UnpublishedRoute {
    blocker: WorkId,
    step: Option<RouteStep>,
}

impl UnpublishedRoute {
    fn incoming(
        next: WorkId,
        relation: &'static str,
        next_view: RouteView,
        blocker: WorkId,
    ) -> Self {
        Self {
            blocker,
            step: Some(RouteStep {
                hop: UnpublishedHop {
                    next,
                    relation,
                    forward: true,
                },
                view: RouteView::Incoming,
                next_view,
            }),
        }
    }

    fn describe(
        self,
        task: WorkId,
        held: &BTreeMap<WorkId, Self>,
        local: &UnpublishedPaths,
        baseline: &UnpublishedPaths,
    ) -> String {
        let mut path = task.0.to_string();
        let mut step = self.step;
        for _ in 0..8 {
            let Some(edge) = step else { break };
            let UnpublishedHop {
                next,
                relation,
                forward,
            } = edge.hop;
            let view = edge.view.name();
            let arrow = if forward {
                format!(" --{view} {relation}--> ")
            } else {
                format!(" <--{view} {relation}-- ")
            };
            path.push_str(&arrow);
            path.push_str(&next.0.to_string());
            step = match edge.next_view {
                RouteView::Incoming => held[&next].step,
                RouteView::Local => local.toward_unpublished[&next].step,
                RouteView::Baseline => baseline.toward_unpublished[&next].step,
            };
        }
        if step.is_some() {
            path.push_str(" ... ");
            path.push_str(&self.blocker.0.to_string());
        }
        path.push_str(" (unpublished task at the end of the path)");
        path
    }
}

#[derive(Default)]
struct UnpublishedPaths {
    captured: BTreeSet<WorkId>,
    /// Each reached node points one step toward a nearest unpublished task.
    toward_unpublished: BTreeMap<WorkId, UnpublishedRoute>,
}

impl UnpublishedPaths {
    fn record(
        &mut self,
        component: &TaskGraphComponent,
        refusing: &BTreeSet<WorkId>,
        view: RouteView,
    ) {
        let mut adjacent = BTreeMap::<WorkId, Vec<UnpublishedHop>>::new();
        for (&owner, document) in &component.documents {
            for (relation, target) in graph::document_edges(document) {
                adjacent.entry(owner).or_default().push(UnpublishedHop {
                    next: target,
                    relation,
                    forward: false,
                });
                adjacent.entry(target).or_default().push(UnpublishedHop {
                    next: owner,
                    relation,
                    forward: true,
                });
            }
        }
        let mut pending = VecDeque::new();
        for &id in component.documents.keys().chain(&component.missing) {
            self.captured.insert(id);
            if refusing.contains(&id) {
                self.toward_unpublished.insert(
                    id,
                    UnpublishedRoute {
                        blocker: id,
                        step: None,
                    },
                );
                pending.push_back(id);
            }
        }
        while let Some(id) = pending.pop_front() {
            let blocker = self.toward_unpublished[&id].blocker;
            for &hop in adjacent.get(&id).into_iter().flatten() {
                if let Entry::Vacant(entry) = self.toward_unpublished.entry(hop.next) {
                    entry.insert(UnpublishedRoute {
                        blocker,
                        step: Some(RouteStep {
                            hop: UnpublishedHop { next: id, ..hop },
                            view,
                            next_view: view,
                        }),
                    });
                    pending.push_back(hop.next);
                }
            }
        }
    }
}

/// The project that holds `task`, if any project does.
fn connection_project(
    transaction: &rusqlite::Transaction<'_>,
    task: WorkId,
) -> Result<Option<String>, StoreError> {
    use rusqlite::OptionalExtension;
    Ok(transaction
        .query_row(
            "SELECT project_id FROM work_items WHERE work_id = ?1",
            [task.0.to_string()],
            |row| row.get(0),
        )
        .optional()?)
}

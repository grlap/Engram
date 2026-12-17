//! Durable, project-scoped baselines for a human-resolved task folder.

use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};

use rusqlite::params;
use serde::Serialize;

use super::baseline::{self, Baseline, TaskSyncImportPlanning};
use super::{TaskSyncImportResult, invalid, validate_task_sync_actor};
use crate::{
    ActorContext, CanonicalObject, ObjectId, ProjectId, WorkId,
    storage::{SqliteStore, StoreError},
    task_sync::{
        TaskDocument, TaskSyncRefusal, TaskTree,
        folder_plan::{self, DeltaPlan},
        progress::{ExportProfile, documents_fingerprint},
    },
};

pub(crate) const IMPORT_PLANNING_KIND: &str = "task_sync_import_planning";
const APPLY_OPERATION: &str = "apply_task_sync_folder";

/// Caller-selected folder input. The export basis is the destination-local
/// comparison captured before the human resolves a Git merge.
#[derive(Clone, Copy, Serialize)]
pub struct TaskSyncFolderApply<'a> {
    pub project: &'a ProjectId,
    pub actor: &'a ActorContext,
    pub tree: &'a TaskTree,
    pub export_basis: &'a str,
    pub profile: &'a ExportProfile,
    pub complete: bool,
    /// The admission timestamp is audit data, not an idempotency input.
    #[serde(skip)]
    pub now: DateTime<Utc>,
}

/// The exact shared planning tree selected for a folder export and its
/// destination-local content comparison. A caller retains its own Git-side
/// value before resolving a merge; this is not an identity or authentication
/// assertion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSyncFolderExport {
    pub tree: TaskTree,
    pub export_basis: String,
    pub profile: ExportProfile,
    pub omissions: crate::task_sync::notes::NoteOmissions,
    pub activity_omissions: crate::task_sync::notes::NoteOmissions,
}

impl SqliteStore {
    /// Captures the task and memory components at one SQLite read cut, and
    /// withholds a whole key if its historical task target is not disclosed.
    ///
    /// # Errors
    /// Refuses inconsistent task planning or unreadable canonical storage.
    pub fn export_task_sync_folder_with_memories(
        &self,
        project: &ProjectId,
        profile: &ExportProfile,
        selected: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        resolutions: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
    ) -> Result<
        (
            TaskSyncFolderExport,
            crate::task_sync::memories::ExportOutcome,
        ),
        StoreError,
    > {
        self.work_read_snapshot(|store| {
            let tasks = folder_export_on(&store.connection, project, profile)?;
            let mut memories = store.export_project_memory_sync_with_resolutions(
                project,
                selected,
                resolutions,
            )?;
            let target_ids = tasks
                .tree
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<HashSet<_>>();
            withhold_undisclosed(&mut memories, &target_ids);
            Ok((tasks, memories))
        })
    }

    /// Runs task application and dependent per-key memories in one transaction.
    /// Successful keys retain their writes; a refused key rolls back to its
    /// savepoint. Dry runs leave imported task targets visible until every
    /// memory has been checked, then roll the entire operation back.
    ///
    /// # Errors
    /// Refuses malformed/foreign input, task application errors or transaction
    /// failures. Memory-specific refusals are reported without consuming a key.
    pub fn apply_task_sync_folder_with_memories(
        &mut self,
        request: TaskSyncFolderApply<'_>,
        idempotency_key: &str,
        memories: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        options: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        dry_run: bool,
    ) -> Result<crate::task_sync::memories::FolderImportOutcome, StoreError> {
        self.apply_task_sync_folder_with_memories_checked(
            request,
            idempotency_key,
            memories,
            options,
            dry_run,
            None,
            || Ok(()),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the checked import shares one transaction across task, memory and optional publication confirmation"
    )]
    pub(crate) fn apply_task_sync_folder_with_memories_checked<E: From<StoreError>>(
        &mut self,
        request: TaskSyncFolderApply<'_>,
        idempotency_key: &str,
        memories: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        options: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
        dry_run: bool,
        confirmation: Option<&super::folder_head::FolderExportConfirmation>,
        check_tip: impl FnOnce() -> Result<(), E>,
    ) -> Result<crate::task_sync::memories::FolderImportOutcome, E> {
        validate_memory_selection(request.project, memories, options)?;
        let transaction = self.begin_work_mutation()?;
        if let Some(proof) = confirmation {
            super::incremental::confirm_folder_export_on(
                &transaction,
                proof,
                !memories.is_empty(),
                request.now,
            )?;
        }
        let mut tasks = apply_task_sync_folder_on(&transaction, request, idempotency_key)?;
        tasks.dry_run = dry_run;
        let (results, partial) = import_memories_on(
            &transaction,
            request.project,
            request.actor,
            request.now,
            memories,
            options,
            dry_run,
            &BTreeMap::new(),
        )?;
        check_tip()?;
        if dry_run {
            transaction.rollback().map_err(StoreError::from)?;
        } else {
            transaction.commit()?;
        }
        Ok(crate::task_sync::memories::FolderImportOutcome {
            tasks,
            memories: results,
            memory_partial: partial,
        })
    }

    /// Captures the memory component alone, withholding a whole key whose
    /// historical task target the folder does not disclose. Each target is
    /// looked up by itself, so the capture reads no other task.
    ///
    /// # Errors
    /// Refuses unreadable canonical storage and a target's capture failure.
    pub fn export_task_sync_memories(
        &self,
        project: &ProjectId,
        profile: &ExportProfile,
        selected: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        resolutions: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
    ) -> Result<crate::task_sync::memories::ExportOutcome, StoreError> {
        self.work_read_snapshot(|store| {
            let mut memories = store.export_project_memory_sync_with_resolutions(
                project,
                selected,
                resolutions,
            )?;
            let targets = memories
                .keys
                .values()
                .flat_map(|history| history.revisions.values())
                .filter_map(|revision| match &revision.provenance.retiring_target {
                    Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. }) => {
                        Some(*work_id)
                    }
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            let captured = super::origin::with_origin_scope(&store.connection, || {
                super::capture::capture_on(&store.connection, project, profile, targets)
            })?;
            let disclosed = captured
                .documents
                .iter()
                .filter(|(_, task)| matches!(task, crate::task_sync::CapturedTask::Present(_)))
                .map(|(id, _)| *id)
                .collect::<HashSet<_>>();
            withhold_undisclosed(&mut memories, &disclosed);
            Ok(memories)
        })
    }

    /// Applies admitted folder changes and records their shared baseline
    /// atomically, reporting unapplied tasks individually. A replayed idempotency key returns its receipt
    /// without adding a second baseline event.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid, conflicts with local
    /// planning, or cannot be durably recorded.
    pub fn apply_task_sync_folder(
        &mut self,
        request: TaskSyncFolderApply<'_>,
        idempotency_key: &str,
    ) -> Result<TaskSyncImportResult, StoreError> {
        let transaction = self.begin_work_mutation()?;
        let result = apply_task_sync_folder_on(&transaction, request, idempotency_key)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Exports current shared planning while retaining the latest successful
    /// complete baseline as the later import basis.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored baseline is inconsistent, or when the
    /// current planning projection cannot form a valid task tree. A source
    /// with no prior folder baseline may export its current planning inventory;
    /// its emitted inventory fingerprint is the bootstrap basis.
    pub fn export_task_sync_folder(
        &self,
        project: &ProjectId,
        profile: &ExportProfile,
    ) -> Result<TaskSyncFolderExport, StoreError> {
        self.work_read_snapshot(|store| folder_export_on(&store.connection, project, profile))
    }
}

/// Withhold every key one of whose revisions retires a local task outside
/// `disclosed`.
fn withhold_undisclosed(
    memories: &mut crate::task_sync::memories::ExportOutcome,
    disclosed: &HashSet<WorkId>,
) {
    let withheld = memories.keys.iter().filter_map(|(key, history)| {
        history.revisions.values().any(|revision| matches!(&revision.provenance.retiring_target, Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. }) if !disclosed.contains(work_id))).then_some(key.clone())
    }).collect::<Vec<_>>();
    for key in withheld {
        memories.keys.remove(&key);
        memories
            .withheld
            .push(crate::task_sync::memories::WithheldKey {
                key,
                reason: "historical retirement target is outside selected task profile".into(),
            });
    }
}

/// Refuse a memory selection of another project or key, or a resolution for
/// a key that is not selected.
pub(super) fn validate_memory_selection(
    project: &ProjectId,
    memories: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    options: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
) -> Result<(), StoreError> {
    for (key, selected) in memories {
        selected.validate()?;
        if key != &selected.key || &selected.project_id != project {
            return Err(invalid("memory component belongs to another project/key"));
        }
    }
    if options.keys().any(|key| !memories.contains_key(key)) {
        return Err(invalid("memory resolution names an absent selected key"));
    }
    Ok(())
}

/// Import each selected memory key inside the caller's transaction, after
/// the task changes it may depend on. A refused key rolls back to its own
/// savepoint and is reported; the second value is whether any key was not
/// applied.
#[allow(
    clippy::too_many_arguments,
    reason = "caller transaction, attribution, selected histories, options and deferred task identities"
)]
pub(super) fn import_memories_on(
    transaction: &rusqlite::Transaction<'_>,
    project: &ProjectId,
    actor: &ActorContext,
    now: DateTime<Utc>,
    memories: &BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    options: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
    dry_run: bool,
    pending_targets: &BTreeMap<WorkId, String>,
) -> Result<(Vec<crate::task_sync::memories::KeyImportResult>, bool), StoreError> {
    use crate::task_sync::memories::{ImportRequest, KeyImportResult};
    use std::ops::ControlFlow;
    if memories.is_empty() {
        return Ok((Vec::new(), false));
    }
    let session = actor
        .session_id
        .as_ref()
        .ok_or_else(|| invalid("memory import recorder requires its local session"))?;
    let mut results = Vec::new();
    let mut partial = false;
    for (key, selected) in memories {
        let history =
            crate::storage::project_memory::project_memory_history_on(transaction, project, key)?;
        let defaults = crate::task_sync::memories::ImportOptions::default();
        let options = options.get(key).unwrap_or(&defaults);
        transaction.execute_batch("SAVEPOINT engram_memory_key")?;
        let applied = if options.retire_unseen {
            Err(StoreError::InvalidProjectMemory(
                "retire_unseen is export-only; use export --include-memories --retire-unseen KEY"
                    .into(),
            ))
        } else {
            SqliteStore::import_project_memory_sync_on(
                transaction,
                &ImportRequest {
                    selected,
                    expected_local_head: history.last().map(|entry| &entry.version_id),
                    actor,
                    session_id: session,
                    now,
                    dry_run,
                    merge: options.merge.as_ref(),
                    seed: options.seed.as_ref(),
                    mark_untagged_seed: options.mark_untagged_seed,
                },
                pending_targets,
            )
        };
        match applied {
            Ok(ControlFlow::Break(target)) => {
                transaction
                    .execute_batch("ROLLBACK TO engram_memory_key; RELEASE engram_memory_key")?;
                partial = true;
                results.push(KeyImportResult::Deferred {
                    key: key.clone(),
                    target,
                });
            }
            Ok(ControlFlow::Continue(mut outcome)) => {
                if let Some(conflict) = outcome.concurrent_retirement.take() {
                    transaction.execute_batch(
                        "ROLLBACK TO engram_memory_key; RELEASE engram_memory_key",
                    )?;
                    partial = true;
                    results.push(KeyImportResult::ConcurrentRetirement {
                        key: key.clone(),
                        unseen_revisions: conflict.unseen_revisions,
                        remedy: conflict.remedy,
                    });
                } else {
                    transaction.execute_batch("RELEASE engram_memory_key")?;
                    results.push(KeyImportResult::Applied {
                        key: key.clone(),
                        outcome,
                    });
                }
            }
            Err(error)
                if matches!(
                    error,
                    StoreError::InvalidProjectMemory(_)
                        | StoreError::ProjectMemoryRetired(_)
                        | StoreError::ProjectMemoryRevisionConflict { .. }
                        | StoreError::ProjectMemoryBindingInvalid
                ) =>
            {
                transaction
                    .execute_batch("ROLLBACK TO engram_memory_key; RELEASE engram_memory_key")?;
                partial = true;
                results.push(KeyImportResult::Refused {
                    key: key.clone(),
                    reason: error.to_string(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok((results, partial))
}

pub(super) fn replay_task_sync_folder_on(
    transaction: &rusqlite::Transaction<'_>,
    request: &TaskSyncFolderApply<'_>,
    idempotency_key: &str,
) -> Result<Option<TaskSyncImportResult>, StoreError> {
    let request_object = CanonicalObject::freeze(request)?;
    super::super::feeds::replay_operation(
        transaction,
        APPLY_OPERATION,
        idempotency_key,
        request_object.key(),
    )
}

pub(super) fn update_task_sync_folder_receipt_on(
    transaction: &rusqlite::Transaction<'_>,
    idempotency_key: &str,
    result: &TaskSyncImportResult,
) -> Result<(), StoreError> {
    super::super::receipts::admit_core_receipt(APPLY_OPERATION)?;
    let receipt = serde_json::to_vec(result)?;
    #[cfg(test)]
    super::super::receipts::assert_core_receipt_decodes(APPLY_OPERATION, &receipt);
    let updated = transaction.execute(
        "UPDATE work_operation_results
         SET result_json = ?3
         WHERE operation = ?1 AND idempotency_key = ?2",
        params![APPLY_OPERATION, idempotency_key, receipt],
    )?;
    if updated != 1 {
        return Err(invalid(
            "expected one stored task folder import receipt to update",
        ));
    }
    Ok(())
}

/// Verified snapshot of this store's own committed rebuild export, used only
/// to distinguish post-rebuild local edits from genuine peer divergence on the
/// same task.
pub(super) struct OwnedRebuildBasis<'a> {
    pub(super) tree: &'a TaskTree,
    pub(super) pending: &'a BTreeMap<WorkId, Option<String>>,
}

/// Applies one complete folder inside the caller's transaction; the public
/// method owns commit or rollback of that transaction.
pub(super) fn apply_task_sync_folder_on(
    transaction: &rusqlite::Transaction<'_>,
    request: TaskSyncFolderApply<'_>,
    idempotency_key: &str,
) -> Result<TaskSyncImportResult, StoreError> {
    let request_object = CanonicalObject::freeze(&request)?;
    apply_task_sync_folder_with_hash_on(
        transaction,
        request,
        idempotency_key,
        request_object.key(),
        None,
    )
}

pub(super) fn apply_task_sync_folder_with_hash_on(
    transaction: &rusqlite::Transaction<'_>,
    request: TaskSyncFolderApply<'_>,
    idempotency_key: &str,
    request_hash: &ObjectId,
    owned_basis: Option<&OwnedRebuildBasis<'_>>,
) -> Result<TaskSyncImportResult, StoreError> {
    if idempotency_key.trim().is_empty() {
        return Err(invalid("task folder idempotency key is required"));
    }
    if !request.complete {
        return Err(
            TaskSyncRefusal::InvalidGraph.invalid("task folder import requires a complete folder")
        );
    }
    if request.export_basis.trim().is_empty() {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("task folder import requires a destination export basis"));
    }
    if request.tree.project.project_id != *request.project {
        return Err(TaskSyncRefusal::OriginMismatch
            .invalid("task folder import tree belongs to a different project"));
    }
    request.profile.options().validate()?;
    if request.tree.project.notes_included != request.profile.include_notes {
        return Err(
            TaskSyncRefusal::InvalidGraph.invalid("task folder profile and tree disclosure differ")
        );
    }
    request
        .tree
        .validate_folder()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if let Some(result) = super::super::feeds::replay_operation::<TaskSyncImportResult>(
        transaction,
        APPLY_OPERATION,
        idempotency_key,
        request_hash,
    )? {
        return Ok(result);
    }
    validate_task_sync_actor(request.actor)?;
    let baseline = baseline::load(transaction, request.project)?;
    // Only the note selection is shared; each host keeps its own alias.
    if baseline
        .as_ref()
        .is_some_and(|baseline| baseline.head.include_notes != request.profile.include_notes)
    {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("task folder import note selection differs from its complete baseline"));
    }
    let current = folder_export_on(transaction, request.project, request.profile)?;
    let selected = current
        .tree
        .tasks
        .iter()
        .map(|task| task.id)
        .chain(
            baseline
                .iter()
                .flat_map(|baseline| baseline.tree.tasks.iter().map(|task| task.id)),
        )
        .collect::<HashSet<_>>();
    super::reconciliation::validate_current_heads_on(transaction, request.project, selected)
        .map_err(super::origin::classify_binding)?;

    // Check any verified rebuild head's pending-task fingerprints inside the
    // write transaction before accepting a matching live basis or unchanged
    // fast-path: a local edit that happens to match the carried held document
    // must still refuse as DivergentPlanning rather than admitting a peer
    // descendant over the local revision.
    if let Some(basis) = owned_basis
        && !basis.pending.is_empty()
    {
        let changed_held = super::incremental::held_changed(
            transaction,
            request.project,
            request.profile.include_notes,
            basis.pending,
            basis.pending.keys().copied(),
        )?;
        if !changed_held.is_empty() {
            return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                "task folder import refuses a locally changed planning inventory; resolve against the retained common data commit; {}",
                conflicting_documents_for(&current.tree, request.tree, &changed_held)?,
            )));
        }
    }

    // A head written by a strict delta records no full-folder basis. Its
    // absence never matches: the request's basis is then compared with this
    // folder's freshly computed one, and the head's membership with the tree.
    let basis_matches =
        baseline
            .as_ref()
            .is_some_and(|baseline| match baseline.head.export_basis.as_deref() {
                Some(recorded) => recorded == request.export_basis,
                None => current.export_basis == request.export_basis,
            });
    let membership_matches = match &baseline {
        Some(baseline) if baseline.head.export_basis.is_none() => {
            baseline.head.inventory_root == baseline::tree_root(request.tree)?
                && baseline.head.include_notes == request.profile.include_notes
        }
        _ => true,
    };
    if let Some(baseline) = &baseline
        && basis_matches
        && membership_matches
        && baseline.tree.folder_documents()? == request.tree.folder_documents()?
        && current.tree.folder_documents()? == baseline.tree.folder_documents()?
    {
        let result = TaskSyncImportResult {
            task_count: request.tree.tasks.len(),
            changed: false,
            dry_run: false,
            tasks: Vec::new(),
        };
        super::super::planning::persist_operation_result(
            transaction,
            APPLY_OPERATION,
            idempotency_key,
            request_hash,
            &result,
        )?;
        return Ok(result);
    }
    let preserve_local = if current.export_basis == request.export_basis {
        std::collections::BTreeSet::new()
    } else {
        classify_owned_rebuild_local_edits(
            &current.tree,
            request.tree,
            request.export_basis,
            owned_basis,
        )?
    };
    // One folder admission path, including the first --empty-basis import.
    // With no prior baseline, every genuinely incoming identity is new and
    // omitted local work remains outside shared membership.
    let membership = baseline
        .iter()
        .flat_map(|baseline| baseline.tree.tasks.iter().map(|task| task.id))
        .collect::<HashSet<_>>();
    let plan = folder_plan::plan_preserving_local(
        &current.tree,
        request.tree,
        &membership,
        &preserve_local,
    )?;
    apply_planned_changes(
        transaction,
        request,
        &plan,
        &current.tree,
        baseline.as_ref(),
        idempotency_key,
        request_hash,
    )
}

/// When the store changed locally after its own committed rebuild, admit only
/// tasks whose incoming document still matches that verified rebuild (leaving
/// the newer local edit untouched and owed to the next export). Any task where
/// both this store and a peer changed the task since the rebuild — or any
/// unverified basis — is still refused as `DivergentPlanning`.
fn classify_owned_rebuild_local_edits(
    local: &TaskTree,
    incoming: &TaskTree,
    export_basis: &str,
    owned_basis: Option<&OwnedRebuildBasis<'_>>,
) -> Result<std::collections::BTreeSet<WorkId>, StoreError> {
    let refuse_all = || -> Result<std::collections::BTreeSet<WorkId>, StoreError> {
        Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
            "task folder import refuses a locally changed planning inventory; resolve against the retained common data commit; {}",
            conflicting_documents(local, incoming)?,
        )))
    };
    let Some(basis) = owned_basis else {
        return refuse_all();
    };
    if basis.tree.project != local.project
        || documents_fingerprint(&basis.tree.folder_documents()?) != export_basis
    {
        return refuse_all();
    }
    let local_map = local
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    let basis_map = basis
        .tree
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    let incoming_map = incoming
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    let mut divergent = std::collections::BTreeSet::new();
    let mut preserve_local = std::collections::BTreeSet::new();
    let all_ids = local_map
        .keys()
        .chain(basis_map.keys())
        .chain(incoming_map.keys())
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    for id in all_ids {
        if basis.pending.contains_key(&id) {
            continue;
        }
        let local_doc = local_map.get(&id).copied();
        let basis_doc = basis_map.get(&id).copied();
        let incoming_doc = incoming_map.get(&id).copied();
        if incoming_doc == basis_doc {
            if local_doc != basis_doc {
                if local_doc.is_some() {
                    preserve_local.insert(id);
                } else {
                    divergent.insert(id);
                }
            }
        } else if local_doc != basis_doc {
            divergent.insert(id);
        }
    }
    if !divergent.is_empty() {
        return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
            "task folder import refuses a locally changed planning inventory; resolve against the retained common data commit; {}",
            conflicting_documents_for(local, incoming, &divergent)?,
        )));
    }
    Ok(preserve_local)
}

/// The stale-basis refusal retains both visible sides of each differing task.
/// It grants no automatic merge or last-writer-wins policy.
fn conflicting_documents(local: &TaskTree, incoming: &TaskTree) -> Result<String, StoreError> {
    let local_map = local
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    let incoming_map = incoming
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    let ids = local_map
        .keys()
        .chain(incoming_map.keys())
        .copied()
        .filter(|id| local_map.get(id) != incoming_map.get(id))
        .collect::<std::collections::BTreeSet<_>>();
    conflicting_documents_for(local, incoming, &ids)
}

fn conflicting_documents_for(
    local: &TaskTree,
    incoming: &TaskTree,
    ids: &std::collections::BTreeSet<WorkId>,
) -> Result<String, StoreError> {
    let _ = (local, incoming);
    let mut count = 0;
    let mut conflicts = Vec::new();
    for &id in ids {
        count += 1;
        if conflicts.len() < super::folder_admission::NAMED_CONFLICT_LIMIT {
            conflicts.push(serde_json::json!({
                "task": id,
                "operands_omitted": "metadata_only",
                "next": "inspect the retained local and incoming comparison inputs",
            }));
        }
    }
    Ok(serde_json::to_string(&serde_json::json!({
        "conflicts": conflicts, "omitted_tasks": count - conflicts.len(),
    }))?)
}

/// Applies a classified folder to an enrolled destination: every requested
/// delta is an admitted addition, planning edit, reported completion or
/// execution-free removal, or a visible per-task held/refused result. The
/// baseline records only applied documents, even when
/// no task changes, so a host-local task the folder now carries joins the
/// exchange. It is recorded before the final export check, which therefore
/// reads the new exchange membership.
fn apply_planned_changes(
    transaction: &rusqlite::Transaction<'_>,
    request: TaskSyncFolderApply<'_>,
    plan: &DeltaPlan,
    current: &TaskTree,
    baseline: Option<&Baseline>,
    idempotency_key: &str,
    request_hash: &ObjectId,
) -> Result<TaskSyncImportResult, StoreError> {
    // Budget against this host's own enrolled publication alias (never a peer
    // rendering alias substituted during import); an unset local alias reserves
    // the maximum permitted 64-byte alias width.
    let latest_profiles = super::folder_head::latest_profiles_on(transaction, request.project)?;
    let local_origin_machine = latest_profiles
        .iter()
        .find(|profile| profile.include_notes == request.profile.include_notes)
        .or_else(|| latest_profiles.first())
        .and_then(|profile| profile.origin_machine.clone());
    let publication_profile = ExportProfile {
        include_notes: request.profile.include_notes,
        origin_machine: local_origin_machine,
    };
    let application = super::folder_admission::apply_plan_with_profile(
        transaction,
        plan,
        current,
        request.tree,
        &publication_profile,
        request.actor,
        request.now,
    )?;
    let plan = &application.plan;
    let expected = request
        .tree
        .tasks
        .iter()
        .map(|task| (task.id, task.clone()))
        .collect::<BTreeMap<_, _>>();
    let changed = plan
        .changed_ids()
        .chain(plan.additions())
        .collect::<HashSet<_>>();
    let removed = plan
        .tasks
        .iter()
        .filter_map(|task| matches!(task.delta, folder_plan::TaskDelta::Deleted).then_some(task.id))
        .collect::<HashSet<_>>();
    if plan.additions().next().is_some() || !removed.is_empty() {
        // Admission named every predictable conflict; these remain as the
        // guards that roll the whole folder back.
        if transaction
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some()
        {
            return Err(StoreError::InvalidWorkProjection(
                "a folder change left a dangling reference".into(),
            ));
        }
        audit_origins(transaction, request.project, plan.additions())?;
    }
    let result = TaskSyncImportResult {
        task_count: request.tree.tasks.len(),
        changed: !changed.is_empty() || !removed.is_empty(),
        dry_run: false,
        tasks: application.tasks,
    };
    // Never consume a held/refused incoming document. Use its effective local
    // support document so the baseline agrees with admission's mixed graph;
    // comparing it with the pending incoming value still permits a fresh retry.
    let unapplied = result
        .tasks
        .iter()
        .filter(|task| task.status != super::TaskSyncTaskStatus::Applied)
        .map(|task| task.task)
        .collect::<HashSet<_>>();
    let mut members = baseline
        .iter()
        .flat_map(|baseline| baseline.tree.tasks.iter())
        .map(|task| (task.id, task.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut matching_members_changed = false;
    for task in expected.values() {
        if !unapplied.contains(&task.id) {
            matching_members_changed |= members.get(&task.id) != Some(task);
            members.insert(task.id, task.clone());
        }
    }
    for id in &removed {
        members.remove(id);
    }
    // With no applied delta, record an existing baseline only when matching
    // incoming tasks join it or bring its stored documents up to date. A
    // refusal on its own must leave the baseline alone.
    let existing_baseline_changed = baseline.is_some() && matching_members_changed;
    if !unapplied.is_empty() && !result.changed && !existing_baseline_changed {
        return Ok(result);
    }
    // For admitted (`changed`) tasks whose disclosure can widen after admission
    // — either transitioning out of a restricted label or changing completion
    // text (e.g. reverting a prior completion correction) while notes are
    // enabled — pre-apply `current` hid eligible local notes (or activity on
    // un-restriction). Capture that pre-baseline local disclosure now — after
    // admission filtered held/refused tasks out of `changed` and before
    // `record_baseline` writes the new baseline — deferring completion
    // supersession to the postcondition so it evaluates against the admitted
    // state.
    let mut admitted_pre_baseline_disclosure = std::collections::HashMap::<
        WorkId,
        (
            Vec<crate::task_sync::notes::SharedNote>,
            Option<Vec<crate::task_sync::notes::SharedDecision>>,
            Option<crate::task_sync::activity::ActivityMap>,
        ),
    >::new();
    super::origin::with_origin_scope(transaction, || -> Result<(), StoreError> {
        for before in &current.tasks {
            if !changed.contains(&before.id) {
                continue;
            }
            let Some(incoming) = expected.get(&before.id) else {
                continue;
            };
            if crate::task_sync::notes::restricted(&incoming.labels) {
                continue;
            }
            let unrestricting = crate::task_sync::notes::restricted(&before.labels);
            let completion_text_changed =
                request.profile.include_notes && before.completion != incoming.completion;
            if !unrestricting && !completion_text_changed {
                continue;
            }
            let item = super::super::query::load_work_item(transaction, before.id)?;
            let notes = if request.profile.include_notes {
                super::notes::capture_candidates_without_supersession(
                    transaction,
                    &item,
                    request.profile.origin_machine.as_deref(),
                    true,
                    false,
                )
                .map_err(super::origin::classify_binding)?
                .0
            } else {
                Vec::new()
            };
            let decisions = if unrestricting {
                Some(
                    super::notes::capture_decisions_for_item(transaction, &item, true)
                        .map_err(super::origin::classify_binding)?,
                )
            } else {
                None
            };
            let activity = if unrestricting {
                Some(
                    super::activity::capture_from_projection(
                        transaction,
                        &item,
                        request.profile.origin_machine.as_deref(),
                        false,
                        None,
                    )
                    .map_err(super::origin::classify_binding)?,
                )
            } else {
                None
            };
            admitted_pre_baseline_disclosure.insert(before.id, (notes, decisions, activity));
        }
        Ok(())
    })?;
    // An admitted task can reference an existing, previously unenrolled task
    // whose incoming edit is held/refused. Enrol its LOCAL document as support,
    // never the unapplied incoming value, and close that support transitively.
    let local = current
        .tasks
        .iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();
    super::origin::with_origin_scope(transaction, || -> Result<(), StoreError> {
        for task in members.values_mut() {
            if unapplied.contains(&task.id) {
                let item = super::super::query::load_work_item(transaction, task.id)?;
                let prior = super::shared::retained_for_capture(transaction, &item)?;
                let shared_notes = prior
                    .as_ref()
                    .map_or_else(|| task.notes.clone(), |shared| shared.notes.clone());
                let shared_decisions = prior
                    .as_ref()
                    .map_or_else(|| task.decisions.clone(), |shared| shared.decisions.clone());
                let shared_activity =
                    prior.map_or_else(|| task.activity.clone(), |shared| shared.activity);
                *task = (*local
                    .get(&task.id)
                    .ok_or_else(|| invalid("unapplied baseline task has no local document"))?)
                .clone();
                task.notes = if request.profile.include_notes {
                    shared_notes
                } else {
                    Vec::new()
                };
                task.decisions = if crate::task_sync::notes::restricted(&task.labels) {
                    Vec::new()
                } else {
                    shared_decisions
                };
                task.activity = shared_activity;
            }
        }
        let mut pending = members
            .values()
            .flat_map(super::origin::native_references)
            .collect::<Vec<_>>();
        while let Some(id) = pending.pop() {
            if members.contains_key(&id) {
                continue;
            }
            let task = local
                .get(&id)
                .ok_or_else(|| invalid("partial baseline reference has no local endpoint"))?;
            pending.extend(super::origin::native_references(task));
            let mut support = (*task).clone();
            let item = super::super::query::load_work_item(transaction, id)?;
            let prior = super::shared::retained_for_capture(transaction, &item)?;
            if let Some(prior) = prior {
                support.notes = if request.profile.include_notes {
                    prior.notes
                } else {
                    Vec::new()
                };
                support.decisions = if crate::task_sync::notes::restricted(&support.labels) {
                    Vec::new()
                } else {
                    prior.decisions
                };
                support.activity = prior.activity;
            } else {
                support.notes.clear();
                support.decisions.clear();
                support.activity.clear();
            }
            members.insert(id, support);
        }
        Ok(())
    })?;
    let applied_tree = TaskTree {
        project: request.tree.project.clone(),
        tasks: members.into_values().collect(),
    };
    let mut result = result;
    result.changed |= match baseline {
        None => true,
        Some(baseline) => baseline.tree.folder_documents()? != applied_tree.folder_documents()?,
    };
    let prior_shared_disposals =
        super::shared_disposal::capture_prior_for_plan_on(transaction, request.project, plan)?;
    result.changed |= !prior_shared_disposals.is_empty();
    if result.changed {
        record_baseline(
            transaction,
            request.project,
            baseline,
            &applied_tree,
            &prior_shared_disposals,
            request.export_basis,
            request.profile,
            request.now,
        )?;
    }
    if !prior_shared_disposals.is_empty() {
        let applied_docs = expected
            .iter()
            .filter(|(id, _)| changed.contains(id))
            .map(|(&id, task)| (id, task))
            .collect();
        super::shared_disposal::record_admissions_for_plan_on(
            transaction,
            request.project,
            &prior_shared_disposals,
            &applied_docs,
            request.actor,
            request.now,
        )?;
    }
    for task in request
        .tree
        .tasks
        .iter()
        .filter(|task| changed.contains(&task.id))
    {
        super::reported::refresh_restored_completion_on(
            transaction,
            task,
            request.actor,
            request.now,
        )?;
    }
    if !changed.is_empty() || !removed.is_empty() {
        // Each added or edited task exports exactly as admitted, including
        // the local activity closure produced by a reported completion.
        let applied = folder_export_on(transaction, request.project, request.profile)?;
        let applied = applied
            .tree
            .tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<std::collections::HashMap<_, _>>();
        let previous_tasks = current
            .tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<std::collections::HashMap<_, _>>();
        let baseline_tasks = baseline.map(|baseline| {
            baseline
                .tree
                .tasks
                .iter()
                .map(|task| (task.id, task))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let reported = plan
            .tasks
            .iter()
            .filter_map(|task| match &task.delta {
                folder_plan::TaskDelta::Changed(change)
                    if change.reported_completion || change.reported_disposal =>
                {
                    Some(task.id)
                }
                _ => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let resolved = expected.values().filter(|task| changed.contains(&task.id));
        super::origin::with_origin_scope(transaction, || {
            for task in resolved {
                // The baseline is the exact admitted input. Native facts that
                // existed before admission survive it, and an actual reported
                // completion may additionally close this host's own episode.
                let mut outgoing = task.clone();
                if !crate::task_sync::notes::restricted(&outgoing.labels) {
                    let pre_baseline = admitted_pre_baseline_disclosure.get(&task.id);
                    let before_notes =
                        pre_baseline
                            .map(|(notes, _, _)| notes.as_slice())
                            .or_else(|| {
                                previous_tasks
                                    .get(&task.id)
                                    .map(|before| before.notes.as_slice())
                            });
                    let before_decisions = pre_baseline
                        .and_then(|(_, decisions, _)| decisions.as_deref())
                        .or_else(|| {
                            previous_tasks
                                .get(&task.id)
                                .map(|before| before.decisions.as_slice())
                        });
                    let before_activity = pre_baseline
                        .and_then(|(_, _, activity)| activity.as_ref())
                        .or_else(|| previous_tasks.get(&task.id).map(|before| &before.activity));
                    if let Some(before_notes) = before_notes {
                        let old = baseline_tasks
                            .as_ref()
                            .and_then(|tasks| tasks.get(&task.id));
                        let shared_note_ids = old.map(|old| {
                            old.notes
                                .iter()
                                .map(|note| &note.id)
                                .collect::<std::collections::HashSet<_>>()
                        });
                        let unshared = before_notes
                            .iter()
                            .filter(|note| {
                                !shared_note_ids
                                    .as_ref()
                                    .is_some_and(|ids| ids.contains(&note.id))
                            })
                            .cloned();
                        super::shared::merge_notes(&mut outgoing.notes, unshared)?;
                    }
                    if let Some(before_decisions) = before_decisions {
                        let old = baseline_tasks
                            .as_ref()
                            .and_then(|tasks| tasks.get(&task.id));
                        let shared_decision_ids = old.map(|old| {
                            old.decisions
                                .iter()
                                .map(|decision| &decision.id)
                                .collect::<std::collections::HashSet<_>>()
                        });
                        let unshared = before_decisions
                            .iter()
                            .filter(|decision| {
                                !shared_decision_ids
                                    .as_ref()
                                    .is_some_and(|ids| ids.contains(&decision.id))
                            })
                            .cloned();
                        super::shared::merge_decisions(&mut outgoing.decisions, unshared)?;
                    }
                    if let Some(before_activity) = before_activity {
                        super::shared::merge_activity(
                            &mut outgoing.activity,
                            before_activity.clone(),
                        )?;
                    }
                    if !outgoing.notes.is_empty() {
                        let item = super::super::query::load_work_item(transaction, task.id)?;
                        let candidate_ids: std::collections::BTreeSet<ObjectId> =
                            outgoing.notes.iter().map(|note| note.id.clone()).collect();
                        let superseded =
                            super::shared::native_superseded_completion_record_ids_for_candidates(
                                transaction,
                                &item,
                                &candidate_ids,
                            )?;
                        outgoing
                            .notes
                            .retain(|note| superseded.get(&note.id) != Some(&note.body));
                    }
                    super::activity::advance_known_native(transaction, &mut outgoing)?;
                    if reported.contains(&task.id) {
                        super::activity::after_reported_outcome(transaction, &mut outgoing)?;
                    }
                }
                if applied.get(&task.id).copied() != Some(&outgoing) {
                    return Err(StoreError::InvalidWorkProjection(
                        "a folder change does not export as the folder carries it".into(),
                    ));
                }
            }
            Ok(())
        })?;
        if removed.iter().any(|id| applied.contains_key(id)) {
            return Err(StoreError::InvalidWorkProjection(
                "a folder removal remained in the new exchange membership".into(),
            ));
        }
        // Omitted local nonmembers survive byte-for-byte alongside selected changes.
        let current = current
            .tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<std::collections::HashMap<_, _>>();
        for retained in plan
            .tasks
            .iter()
            .filter(|task| matches!(task.delta, folder_plan::TaskDelta::RetainedLocal))
        {
            if applied.get(&retained.id).copied() != current.get(&retained.id).copied() {
                return Err(StoreError::InvalidWorkProjection(
                    "a folder change rewrote retained local work".into(),
                ));
            }
        }
    }
    // A changed export basis gives a later fresh retry a new intent. Retain
    // this receipt for exact recovery after a lost response. With no applied
    // change the same basis must remain retryable once execution ends.
    if unapplied.is_empty() || !changed.is_empty() || !removed.is_empty() {
        super::super::planning::persist_operation_result(
            transaction,
            APPLY_OPERATION,
            idempotency_key,
            request_hash,
            &result,
        )?;
    }
    Ok(result)
}

/// The final import-origin audit for a folder's newly added tasks.
/// Store-wide cross-project origin audits remain in `doctor`.
fn audit_origins(
    connection: &rusqlite::Connection,
    project: &ProjectId,
    added_ids: impl IntoIterator<Item = WorkId>,
) -> Result<(), StoreError> {
    let mut failures = Vec::new();
    super::origin::verify_imported_items(connection, project, added_ids, &mut failures)?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(StoreError::InvalidWorkProjection(format!(
            "a folder change failed the import origin audit: {}",
            failures.join(", ")
        )))
    }
}

/// Appends the record that turns `baseline` into `tree`: only the tasks that
/// joined, changed or left, chained to the head it was planned against. The
/// append refuses if that head is no longer the latest one.
#[allow(
    clippy::too_many_arguments,
    reason = "baseline recording needs transaction, scope, tree, admitted shared disposals, and metadata"
)]
fn record_baseline(
    transaction: &rusqlite::Transaction<'_>,
    project: &ProjectId,
    baseline: Option<&Baseline>,
    tree: &TaskTree,
    admitted_shared_disposals: &BTreeMap<WorkId, super::shared_disposal::PriorDisposalBasis>,
    export_basis: &str,
    profile: &ExportProfile,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut changes = changes(baseline.map(|baseline| &baseline.tree), tree);
    if !admitted_shared_disposals.is_empty() {
        for task in &tree.tasks {
            if admitted_shared_disposals.contains_key(&task.id) {
                changes.entry(task.id).or_insert_with(|| Some(task.clone()));
            }
        }
    }
    let selected = changes.keys().copied().collect::<Vec<_>>();
    let previous = baseline::entries(transaction, project, selected.iter().copied())?;
    baseline::append(
        transaction,
        project,
        baseline.map(|baseline| baseline.head.record.clone()),
        changes,
        Some(export_basis),
        profile,
        now,
    )?;
    super::reconciliation::advance_on(transaction, project, selected, &previous)?;
    Ok(())
}

/// The members of `next` whose documents differ from `previous`, and the
/// members of `previous` that `next` leaves out.
fn changes(previous: Option<&TaskTree>, next: &TaskTree) -> BTreeMap<WorkId, Option<TaskDocument>> {
    let held = previous.map_or_else(BTreeMap::new, |tree| {
        tree.tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<BTreeMap<_, _>>()
    });
    let mut changes = next
        .tasks
        .iter()
        .filter(|task| held.get(&task.id).copied() != Some(*task))
        .map(|task| (task.id, Some(task.clone())))
        .collect::<BTreeMap<_, _>>();
    let kept = next
        .tasks
        .iter()
        .map(|task| task.id)
        .collect::<HashSet<_>>();
    for id in held.keys().filter(|id| !kept.contains(id)) {
        changes.insert(*id, None);
    }
    changes
}

pub(super) fn folder_export_on(
    connection: &rusqlite::Connection,
    project: &ProjectId,
    profile: &ExportProfile,
) -> Result<TaskSyncFolderExport, StoreError> {
    profile.options().validate()?;
    baseline::validate_note_selection(connection, project, profile.include_notes)?;
    let retired = baseline::retired(connection, project)?;
    let mut captured = super::export_on_with_profile(connection, project, profile)?;
    captured
        .tree
        .tasks
        .retain(|task| !retired.contains(&task.id));
    captured.tree.validate_stored().map_err(|error| {
        TaskSyncRefusal::DivergentPlanning.invalid(format!(
            "task folder export would retain a reference to an exchange-retired task: {error}"
        ))
    })?;
    let export_basis = documents_fingerprint(&captured.tree.folder_documents()?);
    Ok(TaskSyncFolderExport {
        tree: captured.tree,
        export_basis,
        profile: profile.clone(),
        omissions: captured.omissions,
        activity_omissions: captured.activity_omissions,
    })
}

pub(super) fn retained_planning_on(
    connection: &rusqlite::Connection,
    id: &ObjectId,
    project: &ProjectId,
) -> Result<TaskSyncImportPlanning, StoreError> {
    let admitted: i64 = connection.query_row("SELECT COUNT(*) FROM work_feed_entries WHERE feed_kind='project' AND feed_id=?1 AND object_kind=?2 AND object_id=?3",params![&project.0,IMPORT_PLANNING_KIND,id.as_str()],|row|row.get(0))?;
    if admitted != 1 {
        return Err(invalid(
            "folder baseline lacks unique admitted project-feed provenance",
        ));
    }
    let planning: TaskSyncImportPlanning =
        SqliteStore::get_typed_object_on(connection, id, IMPORT_PLANNING_KIND)?
            .ok_or_else(|| invalid("reconciled folder baseline is missing"))?;
    planning.validate(project)?;
    Ok(planning)
}

/// Records `tree` as the latest complete baseline, as the changes against the
/// current one, so a fixture can model an exchange already accepted.
#[cfg(test)]
pub(super) fn record_complete_baseline_for_test(
    store: &mut SqliteStore,
    tree: &TaskTree,
) -> Result<(), StoreError> {
    let transaction = store.begin_work_mutation()?;
    let project = &tree.project.project_id;
    let current = baseline::load(&transaction, project)?;
    let empty_disposals = BTreeMap::new();
    record_baseline(
        &transaction,
        project,
        current.as_ref(),
        tree,
        &empty_disposals,
        &documents_fingerprint(&tree.folder_documents()?),
        &ExportProfile {
            include_notes: tree.project.notes_included,
            origin_machine: None,
        },
        Utc::now(),
    )?;
    transaction.commit()?;
    Ok(())
}

pub(in crate::storage::work) fn planning_project_bytes(bytes: &[u8]) -> Option<ProjectId> {
    let planning = CanonicalObject::decode_bytes::<TaskSyncImportPlanning>(bytes).ok()?;
    planning
        .validate(&planning.project_id)
        .is_ok()
        .then_some(planning.project_id)
}

pub(crate) fn folder_apply_projection(
    object: serde_json::Value,
    project: &ProjectId,
) -> Result<(String, DateTime<Utc>), StoreError> {
    let planning = serde_json::from_value::<TaskSyncImportPlanning>(object)?;
    planning.validate(project)?;
    Ok((
        folder_apply_summary(planning.changes.len()),
        planning.created_at,
    ))
}

pub(crate) fn folder_apply_summary(change_count: usize) -> String {
    format!("task-sync folder apply: {change_count} shared tasks joined, changed or left")
}

//! The ordinary folder imports and the folder head they record.
//!
//! An incremental import reads its changed task documents from a verified
//! Git delta between the recorded comparison commit and the incoming one,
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
    ActorContext, CanonicalObject, ObjectId, ProjectId, WorkId,
    storage::{
        SqliteStore, StoreError, TaskSyncFolderApply, TaskSyncImportResult, TaskSyncTaskResult,
        TaskSyncTaskStatus,
    },
    task_sync::{
        TaskDocument, TaskGraphComponent, TaskSyncRefusal, TaskTree,
        folder_resolution::{
            ComparisonBudget, ComparisonLimit, PendingPlanning, ReleasedTask, TaskComparisonOutput,
            TaskTextOverlap,
        },
        inventory::InventoryRoot,
        progress::ExportProfile,
    },
};

mod legacy;

pub(crate) use legacy::LegacyFolderWrites;

const LOCAL_PLANNING_FRESHNESS_PREFIX: &str = "local planning of ";
const LOCAL_PLANNING_FRESHNESS_MARKER: &str = " changed since the last confirmed export or import;";

/// Returns true when `error` is the transaction-local freshness refusal raised
/// because another local writer edited a touched task after the recorded cut.
pub(crate) fn is_local_planning_freshness_refusal(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::TaskSyncRefused {
            refusal: TaskSyncRefusal::DivergentPlanning,
            inner,
        } if matches!(
            inner.as_ref(),
            StoreError::InvalidWork(message)
                if message.starts_with(LOCAL_PLANNING_FRESHNESS_PREFIX)
                    && message.contains(LOCAL_PLANNING_FRESHNESS_MARKER)
        )
    )
}

/// Provenance for an owned committed rebuild tree passed into a complete
/// import so post-rebuild local edits stay owed instead of refusing against
/// this store's own rebuild.
pub(crate) enum OwnedRebuildSource<'a> {
    /// Backed by an explicit-rebuild `confirmation`: admitted only when
    /// `confirm_folder_export_on` succeeds in this transaction for a proof
    /// produced by an explicit `--rebuild` export.
    Confirmed(&'a TaskTree),
    /// Backed by an owned published rebuild `FolderHead` whose `pending` set
    /// skipped exact journal confirmation, with `tree` read from a Git-verified
    /// reachable rebuild commit: admitted only when SQLite's current
    /// `FolderHead`, baseline cut, and feed continuity verify in this
    /// transaction.
    RecordedHead {
        expected_head_id: &'a ObjectId,
        expected_head: &'a FolderHead,
        tree: &'a TaskTree,
    },
}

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

/// Transient evidence from the committed reader. The old pending paths
/// identify dependents even if the incoming tip withdraws their links.
#[derive(Default)]
pub(crate) struct PendingSelections {
    selected: BTreeSet<WorkId>,
    prior_dependents: BTreeSet<WorkId>,
    pub(crate) deferred: BTreeMap<WorkId, String>,
}

impl PendingSelections {
    pub(crate) fn from_previous<'a>(
        selected: BTreeSet<WorkId>,
        pending_documents: impl Iterator<Item = &'a TaskDocument>,
    ) -> Self {
        let prior_dependents = graph::selection_dependents(pending_documents, &selected)
            .into_keys()
            .collect();
        Self {
            selected,
            prior_dependents,
            deferred: BTreeMap::new(),
        }
    }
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

/// Provenance of the comparison supplied to the folder writer.
#[derive(Clone, Copy)]
pub(crate) enum FolderDeltaBasis<'a> {
    /// The public storage entry point receives an already computed Git delta.
    Caller,
    /// The service reconstructed a journal-free Written comparison.
    Recovered,
    /// Exact prior Git leaves to verify against the keyed membership.
    Verified(&'a BTreeMap<WorkId, [u8; 32]>),
    /// Ref-only sync also owes unchanged neighbours to the next export.
    /// A resolution must recheck local choices even when Git has no delta.
    Sync {
        prior_members: &'a BTreeMap<WorkId, [u8; 32]>,
        decisions: Option<&'a BTreeSet<WorkId>>,
        completion_choices: &'a BTreeMap<WorkId, crate::task_sync::SharedCompletion>,
        acceptance_choices: &'a BTreeSet<WorkId>,
        // Unmerged pending tasks require a pinned peer proof. A present
        // entry with no usable document cannot preserve the claim.
        resolution_peer: &'a BTreeMap<WorkId, Option<TaskDocument>>,
        title_exclusions: &'a BTreeSet<WorkId>,
        deferred: Option<(
            &'a crate::task_sync::progress::ExportCut,
            &'a BTreeSet<WorkId>,
        )>,
    },
}

/// A renewal advances the claim revision without changing the local task
/// or its execution authority. Keep only a comparison key for this sync.
#[derive(Clone, Debug)]
pub(crate) struct HeldClaim {
    basis: ObjectId,
    revision: i64,
}

impl HeldClaim {
    pub(super) fn capture(
        transaction: &rusqlite::Transaction<'_>,
        current: Option<&TaskDocument>,
        now: DateTime<Utc>,
    ) -> Result<Option<Self>, StoreError> {
        let Some(document) = current else {
            return Ok(None);
        };
        let item = super::super::query::load_work_item(transaction, document.id)?;
        let Some(run) = item.active_run_id else {
            return Ok(None);
        };
        let Some(claim) = super::super::query::load_work_claim_optional(transaction, run)? else {
            return Ok(None);
        };
        if claim.state != crate::WorkClaimState::Active
            || claim.expires_at <= now
            || super::super::execution::live_handoff_on(transaction, run, now)?.is_some()
        {
            return Ok(None);
        }
        let basis = CanonicalObject::freeze(&(
            document,
            item.revision,
            run,
            claim.holder,
            claim.claim_id,
            claim.fence,
        ))?;
        Ok(Some(Self {
            basis: basis.key().clone(),
            revision: claim.revision,
        }))
    }

    pub(crate) fn renews(&self, previous: &Self) -> bool {
        self.revision > previous.revision && self.basis == previous.basis
    }
}

/// What an incremental folder import applied, and the head it recorded.
#[derive(Debug)]
pub struct FolderDeltaOutcome {
    pub result: TaskSyncImportResult,
    /// The head selected or appended in this transaction. A pre-commit
    /// observer must verify the record exists before reporting it on retry.
    pub head_id: ObjectId,
    /// Governing edits to pending tasks whose execution hold has ended.
    pub(crate) released: Vec<ReleasedTask>,
    /// Peer edits held by the edited task's own engaged run in this transaction.
    pub(crate) direct_run_holds: BTreeMap<WorkId, Option<HeldClaim>>,
    /// Completion edges in the touched baseline components after overlay.
    pub(crate) required_children: Vec<(WorkId, WorkId)>,
    /// UUIDs and relation names only, before any memory details are appended.
    pub(crate) unpublished_paths: BTreeMap<WorkId, String>,
    pub head: FolderHead,
    pub memories: Vec<crate::task_sync::memories::KeyImportResult>,
    pub memory_partial: bool,
}

pub(crate) struct AppliedSync<'a> {
    pub project: &'a ProjectId,
    pub profile: &'a ExportProfile,
    pub expected: &'a ObjectId,
    pub candidate: &'a str,
    pub planned: &'a crate::task_sync::progress::ExportCut,
    pub memory_position: Option<i64>,
}

impl SqliteStore {
    /// Apply just the selected committed texts. Keep the ordinary source,
    /// membership and cut, and leave the applied tasks pending there so a
    /// subsequent ordinary import can distinguish them from local edits.
    #[allow(
        clippy::too_many_arguments,
        reason = "exact folder basis, selected documents, and tip check share the writer transaction"
    )]
    pub(crate) fn import_selected_folder_tasks(
        &mut self,
        expected_head: &ObjectId,
        head: &FolderHead,
        profile: &ExportProfile,
        actor: &ActorContext,
        selection: &crate::task_sync::git::ImportTaskSelection,
        dry_run: bool,
        now: DateTime<Utc>,
        check_tip: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<TaskSyncImportResult> {
        let transaction = self.begin_work_mutation()?;
        if folder_head::head_on(&transaction, &head.project_id, profile)?
            .as_ref()
            .map(|(id, current)| (id, current))
            != Some((expected_head, head))
        {
            return Err(TaskSyncRefusal::BaselineHeadMoved
                .invalid("another export or import moved the folder basis; retry selected import")
                .into());
        }
        folder_head::require_current_baseline_cut(&transaction, head, true)?;
        let application = origin::with_origin_scope(&transaction, || {
            selected::admit_import_on(&transaction, head, profile, actor, selection, now)
        })?;
        let changed = !application.plan.is_unchanged();
        if changed {
            let mut next = head.clone();
            next.previous = Some(expected_head.clone());
            next.reason = FolderHeadReason::Import;
            // These documents were applied locally ahead of exchange, not
            // removed from the source's outstanding ordinary import.
            next.pending
                .extend(origin::with_origin_scope(&transaction, || {
                    super::incremental::planning_fingerprints(
                        &transaction,
                        &head.project_id,
                        profile.include_notes,
                        application
                            .plan
                            .additions()
                            .chain(application.plan.changed_ids()),
                    )
                })?);
            folder_head::append_on(&transaction, &next)?;
        }
        check_tip()?;
        if !dry_run {
            transaction.commit()?;
        }
        Ok(TaskSyncImportResult {
            task_count: selection.tasks.len(),
            changed,
            dry_run,
            tasks: application.tasks,
        })
    }

    pub(crate) fn require_task_sync_folder_bootstrap(
        &self,
        project: &ProjectId,
        recovery: &str,
    ) -> Result<(), StoreError> {
        self.work_read_snapshot(|store| {
            require_empty_basis_on(&store.connection, project, recovery)
        })
    }

    /// A later export or follow-up merge may already have moved the current
    /// head. Only a committed import leaves this exact record in SQLite.
    pub(crate) fn recorded_sync_import(
        &self,
        project: &ProjectId,
        include_notes: bool,
        id: &ObjectId,
        commit: &str,
    ) -> Result<bool, StoreError> {
        self.work_read_snapshot(|store| {
            let record: Option<FolderHead> =
                Self::get_typed_object_on(&store.connection, id, folder_head::FOLDER_HEAD_KIND)?;
            Ok(record.is_some_and(|head| {
                head.project_id == *project
                    && head.profile.include_notes == include_notes
                    && head.reason == FolderHeadReason::Import
                    && matches!(head.disk, FolderDisk::Committed { commit: oid } if oid == commit)
            }))
        })
    }

    pub(crate) fn sync_memory_position(&self, project: &ProjectId) -> Result<i64, StoreError> {
        crate::storage::project_memory::project_memory_state_on(&self.connection, project)
            .map(|(_, position)| position)
    }

    /// Strict sync admits the process launch under the same writer as the
    /// current keyed head and frontiers. The caller waits outside this scope.
    pub(crate) fn dispatch_applied_sync(
        &mut self,
        AppliedSync {
            project,
            profile,
            expected,
            candidate,
            planned,
            memory_position,
        }: AppliedSync<'_>,
        dispatch: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let tx = self.begin_work_mutation()?;
        let (id, head) = folder_head::head_on(&tx, project, profile)?
            .ok_or_else(|| anyhow::anyhow!("missing sync application basis"))?;
        anyhow::ensure!(
            &id == expected
                && &head.project_id == project
                && head.profile.include_notes == profile.include_notes
                && head
                    .profile
                    .origin_machine
                    .as_ref()
                    .is_none_or(|a| Some(a) == profile.origin_machine.as_ref())
                && head.import_basis().is_some_and(|b| b.commit == candidate)
                && head.pending.is_empty()
                && head.exported.is_empty()
                && !head.rewritten,
            "sync application basis changed or still has pending tasks"
        );
        folder_head::require_current_baseline_cut(&tx, &head, memory_position.is_some())?;
        let current = producing_origin::cut_on(&tx, project)?;
        // Own-export confirmation advances the baseline beyond the planned
        // cut. It also records any edits made during that interval.
        let cut = if head.cut.position > planned.position {
            anyhow::ensure!(
                head.unexported.is_empty(),
                "planning changed during sync export"
            );
            &head.cut
        } else {
            planned
        };
        anyhow::ensure!(current == *cut, "local work changed after sync preparation");
        if let Some(expected) = memory_position {
            let (_, current) =
                crate::storage::project_memory::project_memory_state_on(&tx, project)?;
            anyhow::ensure!(
                current == expected,
                "local memories changed after sync preparation"
            );
        }
        dispatch()
    }

    /// Hold the exact SQLite basis through a private ref transaction.
    pub(crate) fn with_folder_import_basis(
        &mut self,
        project: &ProjectId,
        profile: &ExportProfile,
        expected: &ObjectId,
        local_parent: &str,
        allow_exports: bool,
        update: impl FnOnce(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let transaction = self.begin_work_mutation()?;
        let changed =
            || anyhow::anyhow!("cannot update the sync ref after its SQLite basis changed");
        let (mut id, mut head) =
            folder_head::head_on(&transaction, project, profile)?.ok_or_else(changed)?;
        // Only keep-files cancellation with a saved publication ID may
        // cross subsequent manual exports. An import of the plan would
        // leave an Import head in this chain, even after another export.
        let mut confirmed = None;
        while &id != expected {
            if !allow_exports || head.reason != FolderHeadReason::Export || head.rewritten {
                return Err(changed());
            }
            id = head.previous.ok_or_else(changed)?;
            let previous: FolderHead =
                Self::get_typed_object_on(&transaction, &id, folder_head::FOLDER_HEAD_KIND)?
                    .ok_or_else(changed)?;
            if previous.project_id != *project
                || previous.profile.include_notes != profile.include_notes
            {
                return Err(changed());
            }
            match head.disk {
                FolderDisk::Written { from, .. } => {
                    let same_base = match &previous.disk {
                        FolderDisk::Written { from: prior, .. } => prior == &from,
                        _ => previous.import_basis().as_ref() == Some(&from),
                    };
                    if !same_base {
                        return Err(changed());
                    }
                }
                FolderDisk::Committed { commit }
                    if matches!(previous.disk, FolderDisk::Written { .. }) =>
                {
                    confirmed.get_or_insert(commit);
                }
                _ => return Err(changed()),
            }
            head = previous;
        }
        // Older writers could pin the exact pending export itself.
        let matches = match &head.disk {
            FolderDisk::Committed { commit } => commit == local_parent,
            FolderDisk::Written { .. } if allow_exports && !head.rewritten => {
                folder_head::import_basis_on(&transaction, &head)?
                    .is_some_and(|source| source.commit == local_parent)
            }
            _ => false,
        };
        if !matches {
            return Err(changed());
        }
        update(confirmed.as_deref().unwrap_or(local_parent))?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn check_task_sync_folder_unchanged(
        &self,
        project: &ProjectId,
        profile: &ExportProfile,
        head_id: &ObjectId,
        include_memories: bool,
    ) -> Result<(), StoreError> {
        self.work_read_snapshot(|store| {
            let connection = &store.connection;
            let head = selected_head(
                connection,
                project,
                profile,
                head_id,
                FolderDeltaBasis::Verified(&BTreeMap::new()),
                include_memories,
                None,
            )?;
            let cut = producing_origin::cut_on(connection, project)?;
            super::incremental::require_continuous(
                connection,
                project,
                &head.cut,
                cut.position,
                include_memories,
            )?;
            super::super::feed_tasks::require_coverage(
                connection,
                project,
                head.cut.position,
                cut.position,
            )
        })
    }

    /// Apply one incremental folder import in one transaction.
    ///
    /// # Errors
    /// Refuses a moved or missing folder head, a head with no confirmed commit,
    /// local planning changed since the head for a task the change touches
    /// (remedy: export and commit it first), and every admission refusal.
    pub fn apply_task_sync_folder_delta(
        &mut self,
        request: &FolderDeltaApply<'_>,
    ) -> Result<FolderDeltaOutcome, StoreError> {
        self.apply_task_sync_folder_delta_with_confirmation(
            request,
            None,
            FolderDeltaBasis::Caller,
            !request.memories.is_empty(),
            None,
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
            &PendingSelections::default(),
            |_| Ok(()),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "folder delta transaction inputs including confirmation, basis provenance, branch, resolutions and uncertain notes"
    )]
    pub(crate) fn apply_task_sync_folder_delta_with_confirmation<E: From<StoreError>>(
        &mut self,
        request: &FolderDeltaApply<'_>,
        proof: Option<&super::folder_head::FolderExportConfirmation>,
        basis: FolderDeltaBasis<'_>,
        include_memories: bool,
        custom_branch: Option<&str>,
        resolutions: &BTreeMap<WorkId, &TaskTextOverlap>,
        comparisons: Option<&mut TaskComparisonOutput>,
        uncertain_notes: &BTreeMap<WorkId, BTreeSet<ObjectId>>,
        selection_holds: &PendingSelections,
        check_tip: impl FnOnce(&FolderDeltaOutcome) -> Result<(), E>,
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
            confirmed = super::incremental::confirm_folder_export_on(
                &transaction,
                proof,
                include_memories,
                request.now,
            )?;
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
            apply_on(
                &transaction,
                request,
                basis,
                include_memories,
                custom_branch,
                resolutions,
                comparisons,
                selection_holds,
            )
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
                        let present_ids: std::collections::HashSet<&ObjectId> = document
                            .notes
                            .iter()
                            .map(|present| &present.id)
                            .chain(document.decisions.iter().map(|present| &present.id))
                            .collect();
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
        let mut pending_targets = BTreeMap::new();
        if !request.memories.is_empty() && !selection_holds.deferred.is_empty() {
            for row in &outcome.result.tasks {
                if row.reason.as_deref() == Some("selected_planning_pending")
                    && request.changes.get(&row.task).is_some_and(Option::is_some)
                    && connection_project(&transaction, row.task)?.is_none()
                {
                    pending_targets.insert(row.task, super::super::planning::short_ref(row.task));
                }
            }
        }
        (outcome.memories, outcome.memory_partial) = super::folder::import_memories_on(
            &transaction,
            request.project,
            request.actor,
            request.now,
            request.memories,
            request.memory_options,
            request.dry_run,
            &pending_targets,
        )?;
        // Sync exposes held tasks even when it does not return key receipts.
        if !pending_targets.is_empty() {
            let mut rows = outcome
                .result
                .tasks
                .iter_mut()
                .map(|row| (row.task, row))
                .collect::<BTreeMap<_, _>>();
            for result in &outcome.memories {
                if let crate::task_sync::memories::KeyImportResult::Deferred { key, target } =
                    result
                    && let Some(row) = rows.get_mut(target)
                {
                    let detail = row.detail.get_or_insert_default();
                    detail.push_str(". Memory ");
                    detail.push_str(key);
                    detail.push_str(" waits for this task");
                }
            }
        }
        check_tip(&outcome)?;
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
        let include_memories = !request.memories.is_empty();
        self.apply_task_sync_folder_complete_checked(
            request,
            None,
            None,
            None,
            None,
            &BTreeMap::new(),
            include_memories,
            false,
            || Ok(()),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "complete folder import transaction inputs including optional confirmation, owned rebuild basis, bootstrap guard, basis resolver, uncertain notes and dry-run"
    )]
    pub(crate) fn apply_task_sync_folder_complete_checked<E: From<StoreError>>(
        &mut self,
        request: FolderCompleteApply<'_>,
        confirmation: Option<&super::folder_head::FolderExportConfirmation>,
        owned_rebuild_basis: Option<&OwnedRebuildSource<'_>>,
        empty_basis_recovery: Option<&str>,
        resolve_basis: Option<&dyn Fn() -> Result<String, StoreError>>,
        uncertain_notes: &BTreeMap<WorkId, BTreeSet<ObjectId>>,
        include_memories: bool,
        dry_run: bool,
        check_tip: impl FnOnce() -> Result<(), E>,
    ) -> Result<FolderImportApplied, E> {
        if request.idempotency_key.trim().is_empty() {
            return Err(super::invalid("task folder idempotency key is required").into());
        }
        super::folder::validate_memory_selection(
            request.apply.project,
            request.memories,
            request.memory_options,
        )?;
        let transaction = self.begin_work_mutation()?;
        let project = request.apply.project.clone();
        let profile = request.apply.profile.clone();
        if let Some(recovery) = empty_basis_recovery {
            require_empty_basis_on(&transaction, &project, recovery)?;
        }
        let (actor, now) = (request.apply.actor, request.apply.now);
        let mut dropped_witness_notes: BTreeMap<WorkId, BTreeSet<ObjectId>> = BTreeMap::new();
        let confirmation = match confirmation {
            Some(proof) if request.rebuild => {
                match super::folder_head::require_current_baseline_cut(
                    &transaction,
                    &proof.head,
                    include_memories,
                ) {
                    Ok(()) => Some(proof),
                    Err(StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::IncrementalBasisUnavailable,
                        ..
                    }) => {
                        for (task_id, document) in &proof.changes {
                            let Some(document) = document else { continue };
                            let decision_ids: BTreeSet<ObjectId> = document
                                .decisions
                                .iter()
                                .map(|decision| decision.id.clone())
                                .collect();
                            let note_ids: BTreeSet<ObjectId> = if proof.head.profile.include_notes {
                                document.notes.iter().map(|note| note.id.clone()).collect()
                            } else {
                                BTreeSet::new()
                            };
                            let unadmitted_decisions =
                                super::shared::unadmitted_native_decisions_on(
                                    &transaction,
                                    &project,
                                    *task_id,
                                    &decision_ids,
                                )?;
                            let unadmitted_notes = super::shared::unadmitted_native_notes_on(
                                &transaction,
                                &project,
                                *task_id,
                                &note_ids,
                            )?;
                            if !unadmitted_decisions.is_empty() || !unadmitted_notes.is_empty() {
                                let entry = dropped_witness_notes.entry(*task_id).or_default();
                                entry.extend(unadmitted_decisions);
                                entry.extend(unadmitted_notes);
                            }
                        }
                        None
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            other => other,
        };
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
            .map(|proof| {
                super::incremental::confirm_folder_export_on(
                    &transaction,
                    proof,
                    include_memories,
                    now,
                )
            })
            .transpose()?;
        let previous = confirmed.as_ref().or(request.previous);
        // The head keeps the alias this host last exported under, never the
        // alias of the folder or basis an import read, which may be another
        // host's.
        let current = folder_head::head_on(&transaction, &project, &profile)?;
        if current.as_ref().map(|(id, _)| id) != previous {
            return Err(TaskSyncRefusal::BaselineHeadMoved
                .invalid("another export or import recorded the shared folder first; import again")
                .into());
        }
        let current = current.map(|(_, head)| head);
        // The task request alone identifies documents, not the context in
        // which they were applied. Only an exact retry of the current folder
        // whose baseline cut still owns SQLite's planning baseline may use the
        // receipt that admitted its tip.
        let replay = current
            .as_ref()
            .filter(|head| request.matches_admitted_head(head))
            .map(|head| {
                match super::folder_head::require_current_baseline_cut(
                    &transaction,
                    head,
                    include_memories,
                ) {
                    Ok(()) => {
                        let key = request.operation_key(head.previous.as_ref());
                        super::folder::replay_task_sync_folder_on(
                            &transaction,
                            &request.apply,
                            &key,
                        )
                    }
                    Err(StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::IncrementalBasisUnavailable,
                        ..
                    }) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .transpose()?
            .flatten();
        let replayed = replay.is_some();
        let incoming = request.apply.tree;
        let mut applied_key = None;
        let mut result = if let Some(receipt) = replay {
            receipt
        } else {
            let key = request.operation_key(previous);
            let intent = CanonicalObject::freeze(&request.apply)?;
            let resolved = resolve_basis.map(|resolve| resolve()).transpose()?;
            let owned_basis = match owned_rebuild_basis {
                Some(OwnedRebuildSource::Confirmed(tree))
                    if confirmed.is_some()
                        && request.commit.is_some()
                        && confirmation.is_some_and(|proof| proof.explicit_rebuild) =>
                {
                    confirmation.map(|proof| super::folder::OwnedRebuildBasis {
                        tree,
                        pending: &proof.head.pending,
                    })
                }
                Some(OwnedRebuildSource::RecordedHead {
                    expected_head_id,
                    expected_head,
                    tree,
                }) if request.commit.is_some()
                    && previous == Some(expected_head_id)
                    && current.as_ref() == Some(expected_head)
                    && expected_head.reason == FolderHeadReason::Rebuild =>
                {
                    let baseline_current = match super::folder_head::require_current_baseline_cut(
                        &transaction,
                        expected_head,
                        include_memories,
                    ) {
                        Ok(()) => true,
                        Err(StoreError::TaskSyncRefused {
                            refusal: TaskSyncRefusal::IncrementalBasisUnavailable,
                            ..
                        }) => false,
                        Err(error) => return Err(error.into()),
                    };
                    let continuous = if baseline_current {
                        let current_cut = producing_origin::cut_on(&transaction, &project)?;
                        match super::incremental::require_continuous(
                            &transaction,
                            &project,
                            &expected_head.cut,
                            current_cut.position,
                            include_memories,
                        ) {
                            Ok(()) => true,
                            Err(StoreError::TaskSyncRefused {
                                refusal: TaskSyncRefusal::IncrementalBasisUnavailable,
                                ..
                            }) => false,
                            Err(error) => return Err(error.into()),
                        }
                    } else {
                        false
                    };
                    continuous.then_some(super::folder::OwnedRebuildBasis {
                        tree,
                        pending: &expected_head.pending,
                    })
                }
                _ => None,
            };
            let apply = TaskSyncFolderApply {
                export_basis: resolved.as_deref().unwrap_or(request.apply.export_basis),
                ..request.apply
            };
            let result = super::folder::apply_task_sync_folder_with_hash_on(
                &transaction,
                apply,
                &key,
                intent.key(),
                owned_basis.as_ref(),
            )?;
            applied_key = Some(key);
            result
        };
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
            } else if !result.changed {
                result.changed = true;
                if !dry_run && let Some(key) = applied_key.as_deref() {
                    super::folder::update_task_sync_folder_receipt_on(&transaction, key, &result)?;
                }
            }
            transaction
                .execute_batch("RELEASE first_folder_import")
                .map_err(StoreError::from)?;
        }
        result.dry_run = dry_run;
        let mut guarded_notes = uncertain_notes.clone();
        for (task, notes) in dropped_witness_notes {
            guarded_notes.entry(task).or_default().extend(notes);
        }
        let admitted = baseline::entries(&transaction, &project, guarded_notes.keys().copied())?;
        let held_tasks: BTreeSet<WorkId> = result
            .tasks
            .iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .map(|task| task.task)
            .collect();
        for (task, notes) in &guarded_notes {
            if held_tasks.contains(task)
                || !admitted
                    .get(task)
                    .and_then(|entry| entry.document.as_ref())
                    .is_some_and(|document| {
                        let present_ids: std::collections::HashSet<&ObjectId> = document
                            .notes
                            .iter()
                            .map(|present| &present.id)
                            .chain(document.decisions.iter().map(|present| &present.id))
                            .collect();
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
            &BTreeMap::new(),
        )?;
        if dry_run {
            check_tip()?;
            transaction.rollback().map_err(StoreError::from)?;
            return Ok(FolderImportApplied {
                result,
                head: None,
                memories,
                memory_partial,
            });
        }
        // A receipt replay leaves the current head exactly where it is.
        // A first import that applied nothing, every change held, records no
        // baseline, and an incremental import admits against one. It records
        // no head either: the next import is the same complete one.
        if replayed || super::baseline::head(&transaction, &project)?.is_none() {
            check_tip()?;
            transaction.commit()?;
            return Ok(FolderImportApplied {
                result,
                head: if replayed { current } else { None },
                memories,
                memory_partial,
            });
        }
        let (carried, exported_alias) =
            current.map_or_default(|head| (head.unexported, head.profile.origin_machine));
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
        let decision_pos =
            super::super::decision::current_project_decision_position(&transaction, &project)?;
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
            decision_position: (decision_pos > 0).then_some(decision_pos),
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
        transaction.commit()?;
        Ok(FolderImportApplied {
            result,
            head: Some(next),
            memories,
            memory_partial,
        })
    }
}

impl FolderCompleteApply<'_> {
    fn operation_key(&self, predecessor: Option<&ObjectId>) -> String {
        let tip = self.commit.as_deref().unwrap_or("loose");
        let predecessor = predecessor.map_or("first", ObjectId::as_str);
        format!("{}:folder:{tip}:{predecessor}", self.idempotency_key)
    }

    fn matches_admitted_head(&self, head: &FolderHead) -> bool {
        let same_tip = match (&head.disk, &self.commit) {
            (FolderDisk::Committed { commit: recorded }, Some(incoming)) => recorded == incoming,
            (FolderDisk::Unbound, None) => true,
            _ => false,
        };
        same_tip
            && matches!(
                head.reason,
                FolderHeadReason::Import | FolderHeadReason::Rebuild
            )
            && !head.rewritten
            && head.inventory_root == self.inventory_root
            && head.task_count == self.task_count
    }
}

fn require_empty_basis_on(
    connection: &rusqlite::Connection,
    project: &ProjectId,
    recovery: &str,
) -> Result<(), StoreError> {
    let populated: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items WHERE project_id = ?1)",
        [&project.0],
        |row| row.get(0),
    )?;
    if populated || baseline::head(connection, project)?.is_some() {
        return Err(TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
            "an empty-basis bootstrap requires an empty project with no prior baseline; run `{recovery}` with your saved envelope"
        )));
    }
    Ok(())
}

fn selected_head(
    connection: &rusqlite::Connection,
    project: &ProjectId,
    profile: &ExportProfile,
    expected: &ObjectId,
    basis: FolderDeltaBasis<'_>,
    include_memories: bool,
    custom_branch: Option<&str>,
) -> Result<FolderHead, StoreError> {
    let recovery = crate::task_sync::data_worktree::saved_basis_import_command_for(
        include_memories,
        custom_branch,
    );
    let (id, head) = folder_head::head_on(connection, project, profile)?.ok_or_else(|| {
        TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
            "no recorded folder head; bootstrap an empty project with `--empty-basis` or run `{recovery}` with your saved envelope"
        ))
    })?;
    if id != *expected {
        return Err(TaskSyncRefusal::BaselineHeadMoved
            .invalid("another export or import recorded the shared folder first; import again"));
    }
    let admitted = match basis {
        FolderDeltaBasis::Caller => folder_head::import_basis_on(connection, &head)?.is_some(),
        FolderDeltaBasis::Recovered => {
            !head.rewritten
                && matches!(head.disk, FolderDisk::Written { .. })
                && folder_head::import_basis_on(connection, &head)?.is_some()
        }
        FolderDeltaBasis::Verified(_) | FolderDeltaBasis::Sync { .. } => {
            head.import_basis().is_some()
        }
    };
    if !admitted {
        return Err(TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
            "the folder has no confirmed import basis; preserve the data and confirm the exact export commit before merging, or run `{recovery}` with your saved envelope"
        )));
    }
    if !matches!(basis, FolderDeltaBasis::Caller) {
        folder_head::require_current_baseline_cut(connection, &head, include_memories)?;
    }
    Ok(head)
}

/// An exact publication can establish an empty committed folder without
/// ever appending task planning, as in a memory-only exchange.
fn seed_empty_folder_baseline(
    transaction: &rusqlite::Transaction<'_>,
    head: &FolderHead,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let project = &head.project_id;
    if head.task_count != 0
        || head.inventory_root != InventoryRoot::ZERO
        || head.task_bytes != 0
        || !head.pending.is_empty()
        || !matches!(head.disk, FolderDisk::Committed { .. })
        || baseline::head(transaction, project)?.is_some()
    {
        return Ok(());
    }
    let has_planning_history: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_feed_entries
         WHERE feed_kind = 'project' AND feed_id = ?1
               AND object_kind = 'task_sync_import_planning')",
        [&project.0],
        |row| row.get(0),
    )?;
    if has_planning_history {
        return Err(TaskSyncRefusal::IncrementalBasisUnavailable.invalid(
            "the task baseline projection is missing; run `engram doctor --repair-projections` before importing",
        ));
    }
    baseline::append(
        transaction,
        project,
        None,
        BTreeMap::new(),
        None,
        &head.profile,
        now,
    )?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "committed selection holds accompany the existing delta and resolution inputs"
)]
fn apply_on(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    basis: FolderDeltaBasis<'_>,
    include_memories: bool,
    custom_branch: Option<&str>,
    resolutions: &BTreeMap<WorkId, &TaskTextOverlap>,
    mut comparisons: Option<&mut TaskComparisonOutput>,
    selection_holds: &PendingSelections,
) -> Result<FolderDeltaOutcome, StoreError> {
    let project = request.project;
    let head = selected_head(
        transaction,
        project,
        request.profile,
        request.head,
        basis,
        include_memories,
        custom_branch,
    )?;
    let recovery = crate::task_sync::data_worktree::saved_basis_import_command_for(
        include_memories,
        custom_branch,
    );
    let source = folder_head::import_basis_on(transaction, &head)?.ok_or_else(|| {
        TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
            "the folder has no confirmed import basis; preserve the data and confirm the exact export commit before merging, or run `{recovery}` with your saved envelope"
        ))
    })?;
    let mut published = if matches!(basis, FolderDeltaBasis::Caller) {
        head.exported
            .keys()
            .copied()
            .filter(|id| {
                !request.discarded.contains(id)
                    || request.written.get(id).is_some_and(Option::is_some)
            })
            .collect()
    } else {
        request
            .written
            .iter()
            // A discarded write may follow an earlier committed publication.
            // The recovered document is the member at that earlier commit.
            .filter_map(|(id, document)| document.as_ref().map(|_| id))
            .chain(request.shared.keys())
            .copied()
            .collect::<BTreeSet<_>>()
    };
    let cut = producing_origin::cut_on(transaction, project)?;
    super::incremental::require_continuous(
        transaction,
        project,
        &head.cut,
        cut.position,
        include_memories,
    )?;
    let previous = baseline::entries(transaction, project, request.changes.keys().copied())?;
    let incoming = request.incoming.clone();
    if let FolderDeltaBasis::Verified(prior_members)
    | FolderDeltaBasis::Sync { prior_members, .. } = basis
    {
        for (id, leaf) in prior_members {
            let matching = previous.get(id).is_some_and(|entry| {
                entry.position <= head.cut.position && entry.leaf.as_ref() == Some(leaf)
            });
            if !matching {
                return Err(TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                    "task {} differs from its admitted prior Git member; run `{recovery}` with your saved envelope",
                    id.0
                )));
            }
        }
    }
    // Every local change not yet in the folder: those since the head, and
    // those an earlier import passed over.
    let mut local = super::super::feed_tasks::changed_between(
        transaction,
        project,
        head.cut.position,
        cut.position,
    )?;
    let decision_pos =
        super::super::decision::current_project_decision_position(transaction, project)?;
    local.extend(super::super::decision::changed_between(
        transaction,
        project,
        head.decision_position.unwrap_or(0),
        decision_pos,
    )?);
    local.extend(head.unexported.iter().copied());
    if matches!(&head.disk, FolderDisk::Written { .. }) {
        local.extend(request.discarded.iter().copied());
    }
    // A held task whose governing planning is still what it was when held
    // changed nothing that conflicts here: its claim, release or note of this
    // host's own only adds to it. Such a change stays owed to the export once
    // the hold resolves, and never refuses the import.
    let mut deferred = selection_holds.deferred.clone();
    // Retry incoming dependents with their selected endpoint. A child can
    // first appear in an intermediate commit, before its parent is admitted.
    for (task, root) in graph::selection_dependents(
        request.changes.values().flatten(),
        &selection_holds.deferred.keys().copied().collect(),
    ) {
        deferred.insert(task, format!("this task depends on pending selection {}. Reconcile that selection and retry sync", root.0));
    }
    let mut changes = request.changes.clone();
    let mut set_aside = Vec::new();
    let mut deferred_ids = deferred.keys().copied().collect::<BTreeSet<_>>();
    let mut held_title_choices = BTreeSet::new();
    for (task, detail) in deferred {
        if resolutions.contains_key(&task) {
            return Err(resolution_held(task, &detail));
        }
        changes.remove(&task);
        set_aside.push(TaskSyncTaskResult {
            task,
            status: TaskSyncTaskStatus::Held,
            reason: Some("selected_planning_pending".into()),
            detail: Some(detail),
            completed_conflict: None,
            other_blockers: Vec::new(),
        });
    }
    if let FolderDeltaBasis::Sync {
        decisions: Some(_),
        title_exclusions,
        ..
    } = basis
    {
        for &task in title_exclusions {
            // A governing choice can discard peer planning even if the
            // selected document needs no write to native planning.
            if !deferred_ids.contains(&task)
                && !resolutions.contains_key(&task)
                && connection_project(transaction, task)?.as_deref() == Some(project.0.as_str())
                && let Some(run) =
                    super::folder_admission::engaged_run(transaction, task, request.now)?
            {
                changes.remove(&task);
                deferred_ids.insert(task);
                held_title_choices.insert(task);
                set_aside.push(TaskSyncTaskResult {
                    task,
                    status: TaskSyncTaskStatus::Held,
                    reason: Some("active_run".into()),
                    detail: Some(super::folder_admission::title_resolution_hold_detail(
                        task,
                        &format!("run {}", run.0),
                    )),
                    completed_conflict: None,
                    other_blockers: Vec::new(),
                });
            }
        }
    }
    let changed_held = super::incremental::held_changed(
        transaction,
        project,
        request.profile.include_notes,
        &head.pending,
        local.difference(&deferred_ids).copied(),
    )?;
    let mut comparison_budget = ComparisonBudget::default();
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
        // A run can start after sync captured the operands. Only a local
        // live claim and a title-only choice can proceed to freshness checks.
        if let FolderDeltaBasis::Sync {
            resolution_peer, ..
        } = basis
            && head.pending.contains_key(&task)
            && let Some(run) = super::folder_admission::engaged_run(transaction, task, request.now)?
            && !(open_title_operands(
                &head,
                expected.base.as_ref(),
                expected.local.as_ref(),
                expected.incoming.as_ref(),
            ) && open_title_pair(
                expected.local.as_ref(),
                changes.get(&task).and_then(Option::as_ref),
            ) && resolution_peer
                .get(&task)
                .is_none_or(|peer| open_title_pair(expected.base.as_ref(), peer.as_ref()))
                && has_live_title_claim(transaction, task, request.now)?)
        {
            changes.remove(&task);
            set_aside.push(TaskSyncTaskResult {
                task,
                status: TaskSyncTaskStatus::Held,
                reason: Some("active_run".into()),
                detail: Some(super::folder_admission::title_resolution_hold_detail(
                    task,
                    &format!("run {}", run.0),
                )),
                completed_conflict: None,
                other_blockers: Vec::new(),
            });
            continue;
        }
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
            head_id: request.head.clone(),
            released: Vec::new(),
            direct_run_holds: BTreeMap::new(),
            required_children: Vec::new(),
            unpublished_paths: BTreeMap::new(),
            head,
            memories: Vec::new(),
            memory_partial: false,
        });
    }
    // A held task changed here too conflicts with the other host's bytes. It
    // stays held with its fingerprint at hold time and owed to the export,
    // which names how to resolve it; the rest of the import goes ahead.
    let mut released = Vec::new();
    let mut preserve_planning = BTreeSet::new();
    // A hold may survive its original selection. Keep independently
    // compatible retries as roots for local-only dependents as well.
    let mut retry_roots = selection_holds.selected.clone();
    for &task in &changed_held {
        if resolutions.contains_key(&task) {
            continue;
        }
        let incoming = changes.get(&task).and_then(Option::as_ref);
        let base = request.written.get(&task).map_or_else(
            || {
                comparison_basis
                    .get(&task)
                    .and_then(|entry| entry.document.as_ref())
            },
            Option::as_ref,
        );
        // A selected task may echo the selection. A pending dependent
        // may instead have lost the incoming edit that first held it.
        // Admit shared history while keeping the independent local edit owed.
        let selected = match basis {
            // Caller-supplied deltas have no committed reader. Retain the
            // existing selection echo check against local provenance.
            FolderDeltaBasis::Caller => {
                origin::selected_commit_on(transaction, project, task, comparison_basis.get(&task))?
                    .is_some()
            }
            FolderDeltaBasis::Recovered
            | FolderDeltaBasis::Verified(_)
            | FolderDeltaBasis::Sync { .. } => selection_holds.selected.contains(&task),
        };
        // An execution hold can outlive the selection that blocked this
        // dependent. Its original fingerprint still witnesses the agreed
        // planning even after the prerequisite leaves the pending set.
        let dependent = selection_holds.prior_dependents.contains(&task)
            || match base {
                Some(agreed) if !selected && !matches!(basis, FolderDeltaBasis::Caller) => {
                    head.matches_pending_planning(agreed)?
                }
                _ => false,
            };
        if let Some(incoming) = incoming
            && ((selected && head.matches_pending_planning(incoming)?)
                || (dependent && governing_equal(base, Some(incoming))))
        {
            preserve_planning.insert(task);
            retry_roots.insert(task);
            continue;
        }
        let current = comparison_document(
            transaction,
            &head.profile,
            task,
            comparison_basis.get(&task),
        )?;
        let current_eq_incoming = governing_equal(current.as_ref(), incoming);
        if (selected || dependent) && incoming.is_some() && current_eq_incoming {
            // Both hosts reached the same planning. Normal admission still
            // checks execution, shared history and the prospective graph.
            retry_roots.insert(task);
            continue;
        }
        let engaged = if current.is_some() && matches!(basis, FolderDeltaBasis::Sync { .. }) {
            super::folder_admission::engaged_run(transaction, task, request.now)?
        } else {
            None
        };
        let base_eq_incoming = governing_equal(base, incoming);
        let is_real_overlap =
            !current_eq_incoming && !base_eq_incoming && !governing_equal(base, current.as_ref());
        let keep_live_claim = engaged.is_some()
            && open_title_operands(&head, base, current.as_ref(), incoming)
            && has_live_title_claim(transaction, task, request.now)?;
        let active = engaged.filter(|_| !keep_live_claim);
        // A peer can retract a held change or catch up with our edit
        // before release. Recheck the actual incoming document under the
        // writer, keeping one-sided local planning owed to the next export.
        if let FolderDeltaBasis::Sync { decisions, .. } = basis
            && decisions.is_none_or(|ids| !ids.contains(&task))
            && incoming.is_some()
            && current.is_some()
            && !is_real_overlap
            && active.is_none()
        {
            if base_eq_incoming {
                preserve_planning.insert(task);
            }
            continue;
        }
        let incoming = changes.remove(&task).flatten();
        // A live run is a temporary hold even if planning also changed.
        // Still collect the comparison below for an explicit inspection.
        let mut detail = if let Some(run) = &active {
            format!(
                "Task {} is held by run {}. After release, rerun your original sync invocation with the same options",
                task.0, run.0
            )
        } else {
            let rebuild_flags = crate::task_sync::data_worktree::export_command_flags(
                include_memories,
                head.profile.include_notes,
                head.profile.origin_machine.as_deref(),
                custom_branch,
            );
            format!(
                "this host changed the task's planning while another host's edit was held: apply the held edits to this host's planning first, because `engram task-sync export DIRECTORY --rebuild{rebuild_flags}` writes this host's version over the held one and any held edit not applied here is lost"
            )
        };
        if is_real_overlap {
            let needs_released = matches!(
                basis,
                FolderDeltaBasis::Sync {
                    decisions: None,
                    ..
                }
            ) && current.is_some()
                && active.is_none();
            if comparisons.is_none() && !needs_released {
                detail.push_str(&inline_overlap_detail(&[task], active.is_some())?);
            } else {
                let overlap = TaskTextOverlap {
                    task,
                    incoming_commit: request.incoming.commit.clone(),
                    base: base.cloned(),
                    local: current,
                    incoming,
                };
                match retain_comparison(&mut comparison_budget, &overlap)? {
                    Some(_) if active.is_some() => {
                        detail.push_str(". The comparison exceeds its output limit")
                    }
                    Some(limit) => {
                        detail.push_str(&limit);
                        if comparisons.is_none() {
                            detail.push_str(&inline_overlap_metadata_suffix(&[overlap.task])?);
                        }
                    }
                    None => {
                        if needs_released {
                            released.push(released_task(
                                transaction,
                                &head,
                                overlap.clone(),
                                keep_live_claim,
                            )?);
                        }
                        detail.push_str(&overlap_detail(
                            vec![overlap],
                            comparisons.as_deref_mut(),
                            active.is_some(),
                        )?);
                    }
                }
            }
        }
        set_aside.push(TaskSyncTaskResult {
            task,
            status: TaskSyncTaskStatus::Held,
            reason: Some(
                if active.is_some() {
                    "active_run"
                } else {
                    "local_planning_changed"
                }
                .into(),
            ),
            detail: Some(detail),
            completed_conflict: None,
            other_blockers: Vec::new(),
        });
    }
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
            // A local task absent from the admitted comparison stays owed
            // to the next export unless an earlier selected import already
            // admitted its committed addition.
            (None, Some(_)) if !published.contains(&task) => {
                if head.pending.get(&task).is_some_and(Option::is_some)
                    && origin::selected_addition_on(transaction, project, task)?
                {
                    published.insert(task);
                } else {
                    changes.remove(&task);
                    unpublished.push(task);
                }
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
            "the folder at the incoming commit holds {names}: a task whose id another project in this store already holds, or one that names such a task, so the incremental import takes none of the folder and nothing was imported. Remove those tasks, and every task that names them, from the folder and commit; until then, run `{recovery}` with your saved envelope. A complete import refuses each such task by name, holds the tasks that depend on it and applies the rest"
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
    let legacy_join = match basis {
        FolderDeltaBasis::Caller | FolderDeltaBasis::Recovered => {
            Some(legacy::join(transaction, request, &head)?)
        }
        FolderDeltaBasis::Verified(_) | FolderDeltaBasis::Sync { .. } => None,
    };
    let decisions = match basis {
        FolderDeltaBasis::Sync { decisions, .. } => decisions,
        _ => None,
    };
    let unchanged_neighbour = |id: &WorkId| {
        matches!(basis, FolderDeltaBasis::Sync { .. })
            && decisions.is_none_or(|ids| !ids.contains(id))
            && !request.changes.contains_key(id)
    };
    let beside_retry = local_beside_retry(
        transaction,
        request,
        &head,
        &local,
        &changes,
        retry_roots,
        &selection_holds.prior_dependents,
    )?;
    // A task the last import held is read again at every import, whether or
    // not the incoming commit changed it. Beside this host's unpublished
    // planning it stays held, and the rest of the import goes ahead. Only
    // evaluate local governing differences when retried held tasks are present.
    let mut unpublished_paths = BTreeMap::new();
    if changes.keys().any(|id| head.pending.contains_key(id)) {
        let mut refusing = local
            .iter()
            .filter(|id| {
                !head.pending.contains_key(*id)
                    && !resolutions.contains_key(*id)
                    && !beside_retry.contains(*id)
            })
            .copied()
            .collect::<BTreeSet<_>>();
        // Only the pre-merge export knows which edits it deliberately
        // deferred until a pending task returns. A later change, a Git
        // delta or an explicit choice still requires normal admission.
        // Unchanged deferred neighbours stay owed and undergo graph
        // validation with the restored task in admit_on below.
        // The same proof applies when the peer restored the agreed
        // version and there is no explicit choice or merge resolution.
        if let FolderDeltaBasis::Sync {
            deferred: Some((planned, tasks)),
            ..
        } = basis
            && !refusing.is_disjoint(tasks)
        {
            super::incremental::require_continuous(
                transaction,
                project,
                planned,
                cut.position,
                include_memories,
            )?;
            let later = super::super::feed_tasks::changed_between(
                transaction,
                project,
                planned.position,
                cut.position,
            )?;
            refusing
                .retain(|id| !tasks.contains(id) || later.contains(id) || !unchanged_neighbour(id));
        }
        if !refusing.is_empty() {
            let baseline_agreed =
                baseline::entries(transaction, project, refusing.iter().copied())?;
            for id in refusing.clone() {
                let entry = baseline_agreed.get(&id);
                if entry.is_some_and(|entry| entry.document.is_none()) {
                    refusing.remove(&id);
                    continue;
                }
                let agreed = match request.written.get(&id) {
                    Some(written) => written.as_ref(),
                    None => entry.and_then(|entry| entry.document.as_ref()),
                };
                let incoming_doc = changes.get(&id).and_then(Option::as_ref);
                if agreed.is_none() && incoming_doc.is_none() {
                    continue;
                }
                let current = comparison_document(transaction, &head.profile, id, entry)?;
                if current.as_ref().is_some_and(|current| {
                    agreed.into_iter().chain(incoming_doc).any(|document| {
                        crate::task_sync::shared::governing_equal(document, current)
                    })
                }) {
                    refusing.remove(&id);
                }
            }
        }
        if !refusing.is_empty() {
            unpublished_paths = hold_back_beside_unpublished(
                transaction,
                request,
                &head,
                &published,
                &refusing,
                &mut changes,
                &mut set_aside,
            )?;
        }
        if !unpublished_paths.is_empty() {
            seeds = changes.keys().copied().collect();
            for document in changes.values().flatten() {
                seeds.extend(
                    graph::document_edges(document)
                        .into_iter()
                        .map(|(_, target)| target),
                );
            }
        }
    }
    let committed = match &head.disk {
        FolderDisk::Committed { commit } => Some(commit.as_str()),
        FolderDisk::Written { from, .. } => Some(from.commit.as_str()),
        FolderDisk::Unbound => None,
    };
    // The commit the last export was written onto, when that export never
    // reached a commit: its task files are this host's last known state.
    let written_onto = match &head.disk {
        FolderDisk::Written { from, .. } => Some(from.commit.as_str()),
        FolderDisk::Committed { .. } | FolderDisk::Unbound => None,
    };
    seed_empty_folder_baseline(transaction, &head, request.now)?;
    let publication_profile = ExportProfile {
        origin_machine: head.profile.origin_machine.clone(),
        ..request.profile.clone()
    };
    let (_, application) = selected::admit_on(
        transaction,
        project,
        request.profile,
        &publication_profile,
        request.actor,
        &changes,
        seeds,
        &published,
        preserve_planning.clone(),
        match basis {
            FolderDeltaBasis::Sync {
                completion_choices, ..
            } => Some(completion_choices),
            _ => None,
        },
        match basis {
            FolderDeltaBasis::Sync {
                acceptance_choices, ..
            } => Some(acceptance_choices),
            _ => None,
        },
        |mut read| {
            if let Some(ids) = decisions {
                read.extend(ids.intersection(&local).copied());
            }
            let compared = read
                .intersection(&local)
                .filter(|id| {
                    !head.pending.contains_key(id)
                        && !resolutions.contains_key(id)
                        && !beside_retry.contains(id)
                })
                .copied()
                .collect::<Vec<_>>();
            if compared.is_empty() {
                return Ok(());
            }
            let agreed_entries = baseline::entries(transaction, project, compared.iter().copied())?;
            let mut touched = Vec::new();
            let mut overlap_ids = BTreeSet::new();
            let mut overlaps = BTreeMap::new();
            let mut withheld_comparisons = BTreeMap::new();
            for id in compared {
                let entry = agreed_entries.get(&id);
                // A retired task retains its native history but has no local
                // exchange document. Ordinary addition admission owns its old ID.
                if entry.is_some_and(|entry| entry.document.is_none()) {
                    continue;
                }
                let before = match request.written.get(&id) {
                    Some(written) => written.as_ref(),
                    None => entry.and_then(|entry| entry.document.as_ref()),
                };
                // An exact Git delta distinguishes an absent path from an
                // explicit removal. A neighbour read to validate the graph
                // keeps its local planning and stays owed in `unexported`,
                // including a new local task with no baseline entry yet.
                // Pending IDs are excluded from `compared` above. Their
                // dependencies were checked by hold_back_beside_unpublished.
                // An unrelated pending ID does not change this comparison.
                if unchanged_neighbour(&id) {
                    continue;
                }
                // The original choice is still freshness evidence even if
                // the active-run hold excluded it from scalar admission.
                let incoming_doc = if held_title_choices.contains(&id) {
                    request.changes.get(&id)
                } else {
                    changes.get(&id)
                }
                .and_then(Option::as_ref);
                if before.is_none() && incoming_doc.is_none() {
                    touched.push(id);
                    continue;
                }
                let current = comparison_document(transaction, &head.profile, id, entry)?;
                // Only governing changes conflict. Notes, activity and execution
                // state do not replace shared planning.
                let current_matches_before = governing_equal(before, current.as_ref());
                if current.is_some() && current_matches_before {
                    continue;
                }
                let current_matches_incoming = governing_equal(incoming_doc, current.as_ref());
                if current.is_some() && current_matches_incoming {
                    continue;
                }
                if changes.contains_key(&id)
                    && !current_matches_before
                    && !current_matches_incoming
                    && !governing_equal(before, incoming_doc)
                {
                    if comparisons.is_none() {
                        overlap_ids.insert(id);
                    } else {
                        let overlap = TaskTextOverlap {
                            task: id,
                            incoming_commit: incoming.commit.clone(),
                            base: before.cloned(),
                            local: current,
                            incoming: incoming_doc.cloned(),
                        };
                        match retain_comparison(&mut comparison_budget, &overlap)? {
                            Some(limit) => {
                                withheld_comparisons.insert(id, limit);
                            }
                            None => {
                                overlaps.insert(id, overlap);
                            }
                        }
                    }
                }
                touched.push(id);
            }
            if touched.is_empty() {
                return Ok(());
            }
            let names = touched
                .iter()
                .map(|id| id.0.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            if decisions.is_some() {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                    "stale conflict resolution. Local planning changed for {names} while editing. The resolution has not been applied"
                )));
            }
            let mut comparison = if comparisons.is_none() {
                let ids: Vec<WorkId> = touched
                    .iter()
                    .copied()
                    .filter(|id| overlap_ids.contains(id))
                    .collect();
                inline_overlap_detail(&ids, false)?
            } else {
                let overlaps = touched
                    .iter()
                    .filter_map(|id| overlaps.remove(id))
                    .collect::<Vec<_>>();
                overlap_detail(overlaps, comparisons, false)?
            };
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
                "{LOCAL_PLANNING_FRESHNESS_PREFIX}{names}{LOCAL_PLANNING_FRESHNESS_MARKER} export and commit it, then import again. If the data branch already holds another host's commits merged on top, {}{comparison}",
                crate::task_sync::data_worktree::set_aside_exit(committed, include_memories)
            )))
        },
        request.now,
        true,
        match basis {
            FolderDeltaBasis::Sync {
                title_exclusions, ..
            } => Some(title_exclusions),
            _ => None,
        },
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
            return Err(resolution_held(task, detail));
        }
    }
    let mut pending = super::incremental::planning_fingerprints(
        transaction,
        project,
        request.profile.include_notes,
        unapplied.difference(&preserve_planning).copied(),
    )?;
    // Neither a set-aside edit nor a rejected shared update agreed to the
    // local planning. Keep the hold's fingerprint so the retry sees the edit.
    pending.extend(
        set_aside
            .iter()
            .map(|row| row.task)
            .chain(unapplied.intersection(&preserve_planning).copied())
            .map(|task| (task, head.pending.get(&task).cloned().flatten())),
    );
    // Newly deferred dependents keep their previously agreed planning,
    // so a local edit during the hold will still conflict on retry.
    for row in &set_aside {
        if !head.pending.contains_key(&row.task)
            && let Some(document) = previous
                .get(&row.task)
                .and_then(|entry| entry.document.as_ref())
        {
            pending.insert(
                row.task,
                Some(super::incremental::planning_fingerprint(document.clone())?),
            );
        }
    }
    let applied = changes
        .iter()
        .filter(|(id, _)| !unapplied.contains(id))
        .map(|(id, document)| (*id, document.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut tasks = application.tasks;
    tasks.extend(set_aside);
    let prior_shared_disposals =
        super::shared_disposal::capture_prior_for_plan_on(transaction, project, &application.plan)?;
    if let Some(join) = legacy_join {
        join.finish(
            transaction,
            request,
            &applied,
            &unapplied,
            &changes,
            &published,
        )?;
    } else if !applied.is_empty() {
        let ids = applied.keys().copied().collect::<Vec<_>>();
        let prior = baseline::entries(transaction, project, ids.iter().copied())?;
        let recorded = baseline::head(transaction, project)?.map(|head| head.record);
        let retired_unshared = applied
            .iter()
            .filter_map(|(&id, document)| {
                (document.is_none() && !prior.contains_key(&id) && published.contains(&id))
                    .then_some(id)
            })
            .collect();
        baseline::append_retiring(
            transaction,
            project,
            recorded,
            applied.clone(),
            retired_unshared,
            None,
            request.profile,
            request.now,
        )?;
        reconciliation::advance_on(transaction, project, ids, &prior)?;
    }
    if !prior_shared_disposals.is_empty() {
        let applied_docs = applied
            .iter()
            .filter(|(id, _)| !preserve_planning.contains(id))
            .filter_map(|(&id, doc)| doc.as_ref().map(|task| (id, task)))
            .collect();
        super::shared_disposal::record_admissions_for_plan_on(
            transaction,
            project,
            &prior_shared_disposals,
            &applied_docs,
            request.actor,
            request.now,
        )?;
    }
    for task in applied.values().filter_map(Option::as_ref) {
        if preserve_planning.contains(&task.id) {
            continue;
        }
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
    let mut decision_exists = transaction.prepare_cached(
        "SELECT EXISTS(
             SELECT 1
             FROM work_feed_heads
             WHERE feed_kind = ?1
               AND feed_id = ?2
         )",
    )?;
    for (&id, document) in &applied {
        let Some(doc) = document else {
            continue;
        };
        let id_str = id.0.to_string();
        let has_local_activity =
            claim_exists.query_row([id_str.as_str()], |row| row.get::<_, bool>(0))?;
        let has_native_notes = request.profile.include_notes
            && super::super::sync_projections::has_shareable_native_notes_for_item(
                transaction,
                id,
            )?;
        let eligible_for_decisions = !crate::task_sync::notes::restricted(&doc.labels);
        let has_native_decisions = eligible_for_decisions
            && decision_exists.query_row(
                rusqlite::params![crate::domain::WORK_PLANNING_DECISION_KIND, id_str.as_str()],
                |row| row.get::<_, bool>(0),
            )?;
        let unrestricting_task = eligible_for_decisions
            && previous
                .get(&id)
                .and_then(|entry| entry.document.as_ref())
                .is_some_and(|before| crate::task_sync::notes::restricted(&before.labels));
        if has_native_notes || (unrestricting_task && request.profile.include_notes) {
            present.insert(id);
        } else if !local.contains(&id)
            && (has_local_activity || has_native_decisions || unrestricting_task)
        {
            if preserve_planning.contains(&id) {
                present.insert(id);
                continue;
            }
            // Bounded post-apply recapture check for activity and/or decisions
            // without running full `capture_on` or replaying non-boundary events.
            let item = super::super::query::load_work_item(transaction, id)?;
            let mut differs = false;
            let activity_unchanged_from_clean_baseline = !unrestricting_task
                && head.profile.origin_machine == request.profile.origin_machine
                && previous
                    .get(&id)
                    .and_then(|entry| entry.document.as_ref())
                    .is_some_and(|before| {
                        before.activity == doc.activity && before.lifecycle == doc.lifecycle
                    });
            if has_local_activity && !activity_unchanged_from_clean_baseline {
                let expected_activity = super::activity::capture_from_projection_uncached(
                    transaction,
                    &item,
                    request.profile.origin_machine.as_deref(),
                    false,
                    None,
                )?;
                if expected_activity != doc.activity {
                    differs = true;
                }
            }
            if !differs && (has_native_decisions || unrestricting_task) {
                let mut expected_decisions = super::shared::retained_decisions(transaction, &item)?;
                let native =
                    super::super::decision::native_shared_decisions(transaction, project, id)?;
                super::shared::merge_decisions(&mut expected_decisions, native)?;
                if expected_decisions != doc.decisions {
                    differs = true;
                }
            }
            if differs {
                local.insert(id);
            }
        }
    }
    if !present.is_empty() {
        #[cfg(test)]
        DELTA_IMPORT_RECAPTURES.with(|count| count.set(count.get().saturating_add(present.len())));
        let outgoing = super::capture::capture_on_without_omissions(
            transaction,
            project,
            request.profile,
            present,
        )?;
        for (id, captured) in outgoing.documents {
            if let crate::task_sync::CapturedTask::Present(document) = captured
                && applied.get(&id).and_then(Option::as_ref) != Some(document.as_ref())
            {
                local.insert(id);
            }
        }
    }
    let after = producing_origin::cut_on(transaction, project)?;
    let after_decision_pos =
        super::super::decision::current_project_decision_position(transaction, project)?;
    let next = FolderHead {
        project_id: project.clone(),
        // As in the complete import, the head keeps the alias this host last
        // exported under, whatever alias the import rendered with.
        profile: ExportProfile {
            origin_machine: head.profile.origin_machine.clone(),
            ..request.profile.clone()
        },
        previous: Some(request.head.clone()),
        reason: FolderHeadReason::Import,
        cut: after,
        decision_position: (after_decision_pos > 0).then_some(after_decision_pos),
        // The folder on disk is the incoming commit, held tasks included:
        // the next import reads them again at its own incoming commit.
        inventory_root: incoming.inventory_root,
        task_count: incoming.task_count,
        task_bytes: incoming.task_bytes,
        source: Some(incoming.clone()),
        disk: FolderDisk::Committed {
            commit: incoming.commit,
        },
        pending,
        // The cut moves past the local changes this import did not touch;
        // they stay owed to the next export.
        unexported: local,
        // An import starts the next exchange at the selected committed folder.
        exported: BTreeMap::new(),
        rewritten: false,
    };
    let head_id = folder_head::append_on(transaction, &next)?;
    Ok(FolderDeltaOutcome {
        head_id,
        released,
        direct_run_holds: application.direct_run_holds,
        required_children: application.required_children,
        unpublished_paths,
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

/// After stale versions and direct planning conflicts have been set aside,
/// an incoming successor can be admitted beside local-only dependents.
/// Admission still checks the combined graph and every direct overlap.
fn local_beside_retry(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    head: &FolderHead,
    local: &BTreeSet<WorkId>,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
    mut roots: BTreeSet<WorkId>,
    prior_dependents: &BTreeSet<WorkId>,
) -> Result<BTreeSet<WorkId>, StoreError> {
    if roots.is_empty() || local.is_empty() {
        return Ok(BTreeSet::new());
    }
    let candidates = local
        .iter()
        .copied()
        .filter(|id| !head.pending.contains_key(id) && !request.changes.contains_key(id))
        .collect::<BTreeSet<_>>();
    if candidates.is_empty() {
        return Ok(candidates);
    }
    // Follow links on both sides of the delta before switching to
    // native reverse edges. The local graph may not yet contain the
    // prerequisite that made an existing task wait for this selection.
    let incoming = graph::selection_dependents(changes.values().flatten(), &roots);
    roots.extend(incoming.into_keys());
    roots.extend(prior_dependents);
    roots.retain(|id| changes.get(id).is_some_and(Option::is_some));
    super::closure::native::local_dependents(transaction, request.project, roots, &candidates)
}

fn resolution_held(task: WorkId, detail: &str) -> StoreError {
    TaskSyncRefusal::ImportConflict.invalid(format!(
        "selected task resolution for {} could not apply: {detail}. The import was rolled back; retry the same committed resolution when admission permits it",
        task.0
    ))
}

// A private export before a restoring merge keeps the pending files
// unchanged. Capture the operands on its read snapshot so the merge can
// compare the actual peer tip before deciding whether to open an editor.
// A live claim allows a comparison of titles on otherwise equal open tasks.
pub(super) fn capture_released_planning(
    connection: &rusqlite::Connection,
    head: &FolderHead,
    held: &BTreeMap<WorkId, Option<TaskDocument>>,
    now: DateTime<Utc>,
    conflicting: &mut BTreeSet<WorkId>,
    planning: &mut PendingPlanning,
) -> Result<(), StoreError> {
    let Some(source) = head.import_basis() else {
        return Ok(());
    };
    let entries = baseline::entries(connection, &head.project_id, conflicting.iter().copied())?;
    let mut budget = ComparisonBudget::default();
    for task in conflicting.clone() {
        let Some(incoming) = held.get(&task) else {
            continue;
        };
        let entry = entries.get(&task);
        let Some(current) = comparison_document(connection, &head.profile, task, entry)? else {
            continue;
        };
        let overlap = TaskTextOverlap {
            task,
            incoming_commit: source.commit.clone(),
            base: entry.and_then(|e| e.document.clone()),
            local: Some(current),
            incoming: incoming.clone(),
        };
        let engaged = super::folder_admission::engaged_run(connection, task, now)?.is_some();
        let keep_live_claim = engaged
            && open_title_operands(
                head,
                overlap.base.as_ref(),
                overlap.local.as_ref(),
                overlap.incoming.as_ref(),
            )
            && has_live_title_claim(connection, task, now)?;
        if engaged && !keep_live_claim {
            planning.active = Some(Box::new(overlap));
            return Err(TaskSyncRefusal::ActiveRun.invalid(format!(
                "Task {} is held (active_run). After release, rerun your original sync invocation with the same options",
                task.0
            )));
        }
        if governing_equal(overlap.base.as_ref(), overlap.local.as_ref()) {
            conflicting.remove(&task);
        } else if retain_comparison(&mut budget, &overlap)?.is_none() {
            planning
                .released
                .push(released_task(connection, head, overlap, keep_live_claim)?);
            conflicting.remove(&task);
        }
    }
    Ok(())
}

fn released_task(
    connection: &rusqlite::Connection,
    head: &FolderHead,
    comparison: TaskTextOverlap,
    keep_live_claim: bool,
) -> Result<ReleasedTask, StoreError> {
    let item = super::super::query::load_work_item(connection, comparison.task)?;
    let (publication, _) = super::capture::capture_document_without_omissions_on(
        connection,
        item,
        head.profile.include_notes,
        head.profile.origin_machine.as_deref(),
        false,
        &mut crate::task_sync::notes::NoteOmissions::default(),
    )?;
    Ok(ReleasedTask {
        comparison,
        publication,
        keep_live_claim,
    })
}

fn has_live_title_claim(
    connection: &rusqlite::Connection,
    id: WorkId,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let item = super::super::query::load_work_item(connection, id)?;
    Ok(super::super::planning::SyncTitleClaim::admit(connection, item, now)?.is_some())
}

fn open_title_pair(base: Option<&TaskDocument>, other: Option<&TaskDocument>) -> bool {
    base.zip(other).is_some_and(|(base, other)| {
        crate::task_sync::folder_plan::same_open_planning_except_title(base, other)
    })
}

fn open_title_operands(
    head: &FolderHead,
    base: Option<&TaskDocument>,
    local: Option<&TaskDocument>,
    incoming: Option<&TaskDocument>,
) -> bool {
    if !open_title_pair(base, local) || !open_title_pair(base, incoming) {
        return false;
    }
    let project = crate::task_sync::ProjectDocument {
        format: crate::task_sync::FORMAT.into(),
        project_id: head.project_id.clone(),
        notes_included: head.profile.include_notes,
    };
    [base, local, incoming]
        .into_iter()
        .flatten()
        .all(|doc| crate::task_sync::validate_selected_documents(&project, [doc]).is_ok())
}

fn comparison_document(
    transaction: &rusqlite::Connection,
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
    let (document, _) = super::capture::capture_document_without_omissions_on(
        transaction,
        item,
        profile.include_notes,
        profile.origin_machine.as_deref(),
        true,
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

#[derive(serde::Serialize)]
struct InlineTaskTextOverlap {
    task: WorkId,
    operands_omitted: &'static str,
}

fn inline_overlap_metadata_json(
    tasks: impl IntoIterator<Item = WorkId>,
) -> Result<String, anyhow::Error> {
    use crate::task_sync::folder_resolution::terminal_json;

    let metadata: Vec<InlineTaskTextOverlap> = tasks
        .into_iter()
        .map(|task| InlineTaskTextOverlap {
            task,
            operands_omitted: "metadata_only",
        })
        .collect();
    terminal_json(&metadata)
}

fn inline_overlap_metadata_suffix(tasks: &[WorkId]) -> Result<String, StoreError> {
    let escaped = inline_overlap_metadata_json(tasks.iter().copied())
        .map_err(|e| crate::task_sync::invalid(e.to_string()))?;
    Ok(format!(". task_text_overlaps={escaped}"))
}

impl TaskTextOverlap {
    /// A refused pre-merge export has no import result row. Give its
    /// single held task the same comparison output as a row, rendering default
    /// inline metadata directly from the task ID without serializing operands
    /// and enforcing operand limits only when writing `--comparison-dir`.
    pub(crate) fn active_run_detail(
        self,
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<String, StoreError> {
        if !real_overlap(
            self.base.as_ref(),
            self.local.as_ref(),
            self.incoming.as_ref(),
        ) {
            return Ok(String::new());
        }
        overlap_detail(vec![self], comparisons, true)
    }
}

fn inline_overlap_detail(tasks: &[WorkId], active_run: bool) -> Result<String, StoreError> {
    if tasks.is_empty() {
        return Ok(String::new());
    }
    let escaped = inline_overlap_metadata_json(tasks.iter().copied())
        .map_err(|error| crate::task_sync::invalid(error.to_string()))?;
    if active_run {
        Ok(format!(
            ". Comparison documents are withheld from inline terminal output; rerun with --comparison-dir COMPARISONS to inspect the exact comparison. task_text_overlaps={escaped}"
        ))
    } else {
        Ok(format!(
            ". Comparison documents are withheld from inline terminal output; rerun with --comparison-dir COMPARISONS to write the exact comparison manifest, commit the selected final text, and import it with --task-resolution. task_text_overlaps={escaped}"
        ))
    }
}

fn overlap_detail(
    overlaps: Vec<TaskTextOverlap>,
    comparisons: Option<&mut TaskComparisonOutput>,
    active_run: bool,
) -> Result<String, StoreError> {
    if overlaps.is_empty() {
        return Ok(String::new());
    }
    let Some(output) = comparisons else {
        let tasks: Vec<WorkId> = overlaps.into_iter().map(|overlap| overlap.task).collect();
        return inline_overlap_detail(&tasks, active_run);
    };
    match output.record(overlaps) {
        Ok(()) if active_run => Ok(String::new()),
        Ok(()) => Ok(
            ". Resolve the compared files with Git, then give the generated comparison and exact resolved commit to --task-resolution".into()
        ),
        Err(error) if active_run && error.is::<ComparisonLimit>() => {
            Ok(". The comparison exceeds its output limit".into())
        }
        Err(error) if error.is::<ComparisonLimit>() => Ok(comparison_limit_detail(&error)),
        Err(error) => Err(crate::task_sync::invalid(error.to_string())),
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static COMPARISON_BUDGET_CHARGES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn retain_comparison(
    budget: &mut ComparisonBudget,
    overlap: &TaskTextOverlap,
) -> Result<Option<String>, StoreError> {
    #[cfg(test)]
    COMPARISON_BUDGET_CHARGES.with(|count| count.set(count.get().saturating_add(1)));
    match budget.charge(overlap) {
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
/// that planning. Returns each held task's path to unpublished planning.
fn hold_back_beside_unpublished(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    head: &FolderHead,
    published: &BTreeSet<WorkId>,
    refusing: &BTreeSet<WorkId>,
    changes: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    set_aside: &mut Vec<TaskSyncTaskResult>,
) -> Result<BTreeMap<WorkId, String>, StoreError> {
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
        return Ok(BTreeMap::new());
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
        return Ok(BTreeMap::new());
    }
    *changes = remaining;
    let mut paths = BTreeMap::new();
    for (&task, route) in &held_back {
        let path = route.describe(task, &held_back, &native_paths, &recorded_paths);
        set_aside.push(TaskSyncTaskResult {
            task,
            status: TaskSyncTaskStatus::Held,
            reason: Some("local_planning_unpublished".into()),
            detail: Some(format!(
                "this task depends on unpublished local planning along {path}. Export and commit that planning, then import again to retry this held task"
            )),
            completed_conflict: None,
            other_blockers: Vec::new(),
        });
        paths.insert(task, path);
    }
    Ok(paths)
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

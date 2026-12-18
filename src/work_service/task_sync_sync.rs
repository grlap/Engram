//! Ref-only two-way task sync with isolated conflict worktrees.
//!
//! Ordinary `engram task-sync sync` publishes exclusively via compare-and-swap
//! on the unattached local reference `refs/engram/data/<branch>` (keeping the
//! remote branch `refs/heads/<branch>` unchanged) and never writes to any
//! shared checkout. Genuine divergent conflicts are materialized in an isolated
//! detached worktree under `MAIN/.engram-conflicts/<conflict_id>/`, validated
//! by Engram, and published with write-ahead intent before CAS.

mod publication;
use publication::{Guard, Route};
pub use publication::{PublicationStatus, SyncApplication, SyncPublication};

use super::{
    LocalWorkService, SyncConflictAction,
    task_sync_completion::ChoiceKind,
    task_sync_conflict::{
        CONFLICTS_DIR_NAME, ConflictPhase, ConflictValidation, ImportJournal, ResolutionCheckout,
        SyncConflictState, SyncExportIntent, SyncLegacyJournalMarker, abort_isolated_conflict,
        acquire_sync_lock, admit_fast_forward_layout_and_evidence,
        admit_memory_retirement_targets_in, admit_sync_candidate_commit, branch_staging_dir,
        check_sync_candidate_profile, export_intent_path, finish_published_conflict_cleanup,
        has_export_intent, legacy_journal_marker_path, load_conflict_state, load_export_intent,
        load_legacy_journal_marker, open_isolated_conflict, parse_merge_tree_conflicted_paths,
        pin_export_planned_commit, publish_conflict_resolution, read_repo_shallow_bytes,
        remove_export_intent, remove_legacy_journal_marker, save_export_intent_atomic,
        save_legacy_journal_marker_atomic, sweep_unreferenced_conflict_staging_and_pins,
        sync_admin_dir, sync_invocation, unpin_export_planned_commit,
    },
};
use crate::{
    WorkId,
    storage::{FolderExportConfirmation, FolderSource, TaskSyncTaskResult, TaskSyncTaskStatus},
    task_sync::{
        ProjectDocument, TaskSyncRefusal,
        data_worktree::{
            self, DataWorktree, IgnorePolicySource, IsolatedMergeEnv, MAX_RECURSIVE_MERGE_BASES,
            RefTxOp, admit_tree_structure_and_bounds_in, atomic_sync_ref_tx_sync,
            build_tree_from_admitted_paths, check_added_paths_not_ignored_in, check_commit_in,
            check_ref_at, check_sync_branch_name, commit_exists_in, commit_tree_in,
            committed_memories_tree_oid_in, ensure_direct_ref_in, filter_and_merge_overrides_in,
            is_ancestor_in, replace_tree_envelope_in, resolve_ref_oid, resolve_sync_repository,
        },
        directory,
        folder_plan::{TaskField, same_open_planning_except_title},
        folder_resolution::{PendingPlanning, ReleasedTask, TaskComparisonOutput, TaskTextOverlap},
        git::{self, TaskLink, TaskLinks, ordinary},
        memories::{ImportOutcome, KeyImportResult, WithheldKey},
        progress::ExportProfile,
    },
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Write},
    io,
    path::Path,
};

/// A preview proves only the immutable tree of these exact parents.
/// SQLite admission and publication checks still run on the final commit.
#[derive(Debug)]
struct AdmittedMerge {
    local: String,
    incoming: String,
    tree: String,
    memories: bool,
}

/// Observations belong to one invocation. Only the committed import path
/// calls this observer, including legacy migration and recovery.
pub(super) struct SyncProgress<F> {
    pub(super) on_retirement: F,
    applied: CommittedSyncImports,
    reported: BTreeSet<crate::ObjectId>,
    journal: Option<ImportJournal>,
    pub(super) released: Option<ReleasedPlanning>,
    pub(super) resolving: Vec<TaskTextOverlap>,
    /// Pinned peer versions where the pending overlap uses an older local tip.
    pub(super) resolution_peer: BTreeMap<WorkId, Option<crate::task_sync::TaskDocument>>,
    pub(super) opening: ConflictOpening,
    preview: Option<AdmittedMerge>,
    deferred_merge: Option<DeferredMerge>,
    // Only for this invocation, after the destination and profile checks.
    private_recovery: Option<PrivateRecovery>,
    guard: Option<Guard>,
    application: Option<(String, crate::ObjectId, bool)>,
    status: Option<PublicationStatus>,
}

enum PrivateRecovery {
    Resolution(String),
    Checkout(String),
    Comparison { local: String, incoming: String },
}

// Memory checks can decode fetched or attached documents before a merge
// or editor exists. Carry the actual comparison pair on failure.
#[derive(Debug, thiserror::Error)]
#[error("check memory revisions at {local} against {incoming}")]
struct MemoryComparison {
    local: String,
    incoming: String,
}

impl MemoryComparison {
    fn new(local: &str, incoming: &str) -> Self {
        Self {
            local: local.to_owned(),
            incoming: incoming.to_owned(),
        }
    }
}

/// Classify the operation without interpolating the underlying diagnostic.
/// Even a decoder or importer error can quote arbitrary document text.
#[derive(Debug, thiserror::Error)]
pub(super) enum ResolutionIssue {
    #[error("could not fetch or verify the remote data branch")]
    Remote,
    #[error("the resolution no longer matches the peer")]
    Stale,
    #[error("a local hold or import refusal blocked the resolution")]
    Held,
    #[error("the importer refused the resolution")]
    ImportRefused,
    #[error("could not verify the checkout or publish the resolution")]
    Publication,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "cannot safely replay {local} against {incoming}. Preserve the private ref and any pending resolution. Relay both commit IDs to the incoming branch owner to reconcile the competing edits. Once the remote is compatible, rerun your original sync invocation with --no-push and all original store, destination and profile options. Use a fresh comparison directory if selected."
)]
struct ReplayRefusal {
    local: String,
    incoming: String,
}

#[derive(Debug, thiserror::Error)]
enum ActiveRunHold {
    #[error("Task {0} is held (active_run). Retry sync after release")]
    Held(uuid::Uuid),
    #[error("Task {0} is held (active_run). {1}. Retry sync after release")]
    Overlap(uuid::Uuid, &'static str),
    #[error(
        "Cannot confirm the active_run hold. Blocking local_planning_unpublished path {0}. Resolve the dependency before retrying sync"
    )]
    Unpublished(String),
    #[error(
        "Local planning changed on previously held task {0}. Retry sync to reconcile the competing edits"
    )]
    Changed(uuid::Uuid),
}

fn blocked_by_active_run(id: WorkId, reason: &'static str) -> anyhow::Error {
    anyhow::Error::new(TaskSyncRefusal::ActiveRun.invalid("merge blocked before publication"))
        .context(ActiveRunHold::Overlap(id.0, reason))
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Cannot separate task {start} during merge. Blocking {relation} link from {owner} to {target}. Retry sync after resolving the active_run hold"
)]
struct LinkedHold {
    start: uuid::Uuid,
    owner: uuid::Uuid,
    relation: &'static str,
    target: uuid::Uuid,
}

fn private_sync_error(
    error: &anyhow::Error,
    output: &mut TaskComparisonOutput,
    recovery: &PrivateRecovery,
) -> anyhow::Error {
    output.validation_detail = Some(format!("{error:#}"));
    let message = private_sync_message(error, recovery);
    // Keep the machine-readable family, but never attach the original
    // cause chain to an error that will be rendered on the terminal.
    if let Some(refusal) = error.downcast_ref::<CompletionImportRefusal>() {
        if error.is::<ChoiceGitVersion>() {
            return anyhow::Error::new(*refusal).context(ChoiceGitVersion);
        }
        anyhow::Error::msg(message).context(*refusal)
    } else if let Some(crate::storage::StoreError::TaskSyncRefused { refusal, .. }) =
        error.downcast_ref()
    {
        refusal.invalid(message).into()
    } else {
        anyhow::Error::msg(message)
    }
}

fn private_sync_message(error: &anyhow::Error, recovery: &PrivateRecovery) -> String {
    if let Some(version) = error.downcast_ref::<ChoiceGitVersion>() {
        return format!("{version}. Use a fresh --comparison-dir");
    }
    if let Some(choice) = error.downcast_ref::<super::task_sync_completion::InvalidChoice>() {
        return choice.to_string();
    }
    if let Some(file) = error.downcast_ref::<super::task_sync_conflict::UnresolvedTaskFile>() {
        return file.to_string();
    }
    if let Some(refusal) = error.downcast_ref::<ReplayRefusal>() {
        return refusal.to_string();
    }
    let recovery = match recovery {
        PrivateRecovery::Resolution(commands) => commands,
        PrivateRecovery::Checkout(commit) => {
            return format!(
                "Invalid project envelope at data checkout {commit}. See validation.json in the comparison output. Restore a valid envelope before rerunning the original sync with a fresh --comparison-dir"
            );
        }
        PrivateRecovery::Comparison { local, incoming } => {
            if let Some(link) = error.downcast_ref::<LinkedHold>() {
                return format!(
                    "{link} with a fresh --comparison-dir. local_parent={local} incoming_parent={incoming}"
                );
            }
            if let Some(hold) = error.downcast_ref::<ActiveRunHold>() {
                return format!(
                    "{hold} with a fresh --comparison-dir. local_parent={local} incoming_parent={incoming}. See validation.json in the comparison output"
                );
            }
            let reason = if is_local_merge_contention_error(error) {
                "Local planning is busy or changed"
            } else if let Some(crate::storage::StoreError::TaskSyncRefused { refusal, .. }) =
                error.downcast_ref()
            {
                refusal.code()
            } else {
                "Could not reconcile the data commits"
            };
            return format!(
                "{reason}. local_parent={local} incoming_parent={incoming}. See validation.json in the comparison output. Preserve local work and report both commit IDs to the exchange owner. After correction, rerun the original sync with all its options and a fresh --comparison-dir"
            );
        }
    };
    let reason = match error.downcast_ref::<ResolutionIssue>() {
        Some(ResolutionIssue::Remote) => {
            "Remote verification failed. Check the connection and branch before retrying"
        }
        Some(ResolutionIssue::Stale) => {
            "Peer validation failed. For a stale conflict resolution, cancel with --keep-files and reopen on fresh inputs"
        }
        Some(ResolutionIssue::Held) => "Import blocked. Resolve any active hold before retrying",
        Some(ResolutionIssue::ImportRefused) => "The importer refused the resolution",
        Some(ResolutionIssue::Publication) => {
            "Publication failed. Check the branch and private ref before retrying"
        }
        None => match error.downcast_ref::<crate::storage::StoreError>() {
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: TaskSyncRefusal::DivergentPlanning,
                ..
            }) => "Stale conflict resolution. Cancel with --keep-files and reopen on fresh inputs",
            _ if is_local_merge_contention_error(error) => {
                "Local planning is busy or changed. Check active holds before retrying"
            }
            _ => "Resolution validation or recovery failed",
        },
    };
    format!("{reason}. See validation.json in the comparison output. {recovery}")
}

/// The import that reported released overlaps also recorded which
/// independent local edits are still owed on that exact head.
pub(super) struct ReleasedPlanning {
    pub(super) head: crate::ObjectId,
    pub(super) overlaps: Vec<ReleasedTask>,
    pub(super) retry_unpublished: bool,
    pub(super) unexported: BTreeSet<WorkId>,
}

impl ReleasedPlanning {
    fn needs_export(&self, repo: &Path, tip: &str, incoming: &str) -> Result<bool> {
        if self.unexported.is_empty() || tip == incoming {
            return Ok(false);
        }
        let changed = changed_task_paths(repo, tip, incoming)?;
        Ok(self
            .unexported
            .iter()
            .any(|id| changed.contains(&format!(".engram/tasks/{}.json", id.0))))
    }
}

/// Evidence captured before materializing the isolated merge.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct ConflictOpening {
    // The original configured fetch destination, retained only if it also
    // matches the single effective push destination at conflict opening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<crate::ObjectId>,
    receipts: Vec<(String, ImportSummary)>,
    // Private comparison commit containing the released local edits. Its
    // parent contains the corresponding agreed versions, then the real tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) held: Option<HeldOperands>,
    pub(super) deferred: Option<super::task_sync_folder_export::DeferredPlanning>,
}

impl ConflictOpening {
    pub(super) async fn for_conflict(&self, repo: &Path, remote: &str) -> Self {
        let mut opening = self.clone();
        // Ordinary sync supports more transports than strict recovery.
        // If proof is unavailable, keep the editor and ordinary recovery.
        if let Some(target) = &self.target {
            let current = Route::configured_target(repo, remote).await;
            if current.as_ref().ok() != Some(target) {
                opening.target = None;
            }
        }
        opening
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct HeldOperands {
    pub(super) local: String,
    // When export omitted retained history, a child of the staging
    // commit keeps the exact comparison for the writer's stale check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) captured: Option<String>,
    pub(super) incoming: String,
    // Older openings contained only held decisions. A mixed opening
    // also has ordinary Git decisions, which must never authorize
    // replacing unpublished SQLite planning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private: Option<PrivateComparison>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PrivateComparison {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operand: Option<String>,
    held_tasks: BTreeSet<WorkId>,
    // The preview contains Git markers on these paths. The private
    // parent retains the pending document SQLite compared against.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unmerged_held: BTreeSet<WorkId>,
    validation_base: Option<String>,
    shallow: Option<String>,
}

impl<F> SyncProgress<F> {
    fn new(on_retirement: F) -> Self {
        Self {
            on_retirement,
            applied: CommittedSyncImports::default(),
            reported: BTreeSet::new(),
            journal: None,
            released: None,
            resolving: Vec::new(),
            resolution_peer: BTreeMap::new(),
            opening: ConflictOpening::default(),
            preview: None,
            deferred_merge: None,
            private_recovery: None,
            guard: None,
            application: None,
            status: None,
        }
    }

    // Building an initial comparison can fail before an editor exists.
    // Retain only the real exchange IDs for the public diagnostic. A
    // follow-up merge must keep the pending resolution's exact commands.
    fn comparison_failed(&mut self, local: &str, incoming: &str) {
        self.private_recovery
            .get_or_insert_with(|| PrivateRecovery::Comparison {
                local: local.to_owned(),
                incoming: incoming.to_owned(),
            });
    }

    // A clean checkout can already contain the peer's envelope. On
    // first migration there may be no private parent to report yet.
    fn checkout_profile_error(
        &mut self,
        error: &anyhow::Error,
        local: Option<&str>,
        checkout: &str,
    ) {
        if matches!(
            error.downcast_ref(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: TaskSyncRefusal::MemoryExportBasisInvalid,
                ..
            })
        ) {
            if let Some(local) = local {
                self.comparison_failed(local, checkout);
            } else {
                self.private_recovery
                    .get_or_insert_with(|| PrivateRecovery::Checkout(checkout.to_owned()));
            }
        }
    }

    // An import can commit before a conflict even starts opening. Save
    // the proposed receipt inside the writer transaction. Recovery only
    // credits an exact Import head that survived SQLite COMMIT.
    pub(super) fn prepare_import(
        &self,
        commit: &str,
        outcome: &crate::storage::FolderDeltaOutcome,
    ) -> Result<()> {
        // A competing local edit can leave the Git path, task UUID and
        // active_run reason unchanged. Recheck the hold at the import cut.
        if let Some(merge) = &self.deferred_merge {
            for row in &outcome.result.tasks {
                if !merge.held.contains(&row.task) {
                    continue;
                }
                if changed_held_planning(row) {
                    return Err(anyhow::Error::new(
                        TaskSyncRefusal::DivergentPlanning
                            .invalid("competing planning on a deferred task"),
                    )
                    .context(ActiveRunHold::Changed(row.task.0)));
                }
                if row.status == TaskSyncTaskStatus::Applied {
                    continue;
                }
                if let Some(path) = outcome.unpublished_paths.get(&row.task) {
                    return Err(anyhow::Error::new(
                        TaskSyncRefusal::ActiveRun.invalid("merge blocked before publication"),
                    )
                    .context(ActiveRunHold::Unpublished(path.clone())));
                }
                if row.status != TaskSyncTaskStatus::Held
                    || row.reason.as_deref() != Some("active_run")
                {
                    return Err(blocked_by_active_run(
                        row.task,
                        "The original direct hold no longer applies",
                    ));
                }
                check_direct_hold(outcome, row.task, merge.claims.get(&row.task))?;
            }
        }
        if let Some(journal) = &self.journal {
            let mut summary = ImportSummary::from_outcome(outcome);
            // The ref may land before SQLite commits. Keep the export cut
            // with this proposal even when a replay only records holds.
            if let (Some(plan), Some(previous)) = (&self.opening.deferred, &outcome.head.previous) {
                summary.deferred = Some((previous.clone(), plan.clone()));
            }
            if summary.task_count != 0 || summary.memory_count != 0 || summary.deferred.is_some() {
                journal.prepare(&self.opening.receipts, commit, summary)?;
            }
        }
        Ok(())
    }

    pub(super) fn confirmed(&mut self, commit: &str, head: crate::ObjectId, complete: bool) {
        if self.status.is_some() {
            self.application = Some((commit.to_owned(), head, complete));
        }
    }

    pub(super) fn committed(&mut self, commit: &str, outcome: &crate::storage::FolderDeltaOutcome) {
        if let Some(report) = self.applied.deferred.last_mut() {
            report.pending_candidate = Some(commit.to_owned());
        }
        if let Some(merge) = &mut self.deferred_merge {
            merge
                .held
                .retain(|id| outcome.head.pending.contains_key(id));
            if merge.held.is_empty() {
                self.deferred_merge = None;
            } else {
                merge
                    .required_children
                    .clone_from(&outcome.required_children);
            }
        }
        self.confirmed(
            commit,
            outcome.head_id.clone(),
            !outcome.memory_partial
                && !memory_refused(&outcome.memories)
                && outcome
                    .result
                    .tasks
                    .iter()
                    .all(|t| t.status == TaskSyncTaskStatus::Applied)
                && outcome.head.pending.is_empty()
                && outcome
                    .head
                    .import_basis()
                    .is_some_and(|source| source.commit == commit),
        );
        let summary = ImportSummary::from_outcome(outcome);
        if !outcome.result.tasks.is_empty() || summary.memory_count != 0 || outcome.memory_partial {
            self.record_import(commit, summary);
        }
    }

    // A follow-up conflict replaces the first conflict record. Carry
    // verified prior imports into its opening alongside fresh commits.
    fn record_import(&mut self, commit: &str, summary: ImportSummary) {
        // The journal and the conflict record can overlap even after a
        // later commit evicted the oldest entry from the saved window.
        if !self.reported.insert(summary.head_id.clone()) {
            return;
        }
        let receipts = &mut self.opening.receipts;
        if summary.task_count != 0 || summary.memory_count != 0 {
            let _ = write_import_report(
                &mut self.applied.details,
                commit,
                summary.task_count,
                summary.memory_count,
                &summary.tasks,
                &summary.memories,
            );
            self.applied.task_count += summary.task_count;
            self.applied.memory_count += summary.memory_count;
            if receipts.len() == ImportSummary::MAX_RECEIPTS {
                receipts.remove(0);
            }
            receipts.push((commit.to_owned(), summary));
            // A full window may have dropped older entries on a prior retry.
            self.applied.counts_incomplete |= receipts.len() == ImportSummary::MAX_RECEIPTS;
        }
    }
}

// Preserve the same bounded identifiers across a crash as on an ordinary
// refusal. Never retain document text or replay the retirement callback.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ImportSummary {
    head_id: crate::ObjectId,
    #[serde(default)]
    include_notes: bool,
    task_count: usize,
    memory_count: usize,
    tasks: Vec<WorkId>,
    memories: Vec<String>,
    // Only the journal's final proposal carries this recovery hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deferred: Option<(
        crate::ObjectId,
        super::task_sync_folder_export::DeferredPlanning,
    )>,
}

impl ImportSummary {
    const SAMPLE: usize = 64;
    // Covers migration, recovery and both passes through the exchange.
    const MAX_RECEIPTS: usize = 16;

    fn from_outcome(outcome: &crate::storage::FolderDeltaOutcome) -> Self {
        let tasks = outcome
            .result
            .tasks
            .iter()
            .filter(|task| task.status == TaskSyncTaskStatus::Applied)
            .map(|task| task.task);
        let memories = outcome.memories.iter().filter_map(|entry| match entry {
            KeyImportResult::Applied { key, outcome } if !outcome.duplicate => Some(key),
            _ => None,
        });
        Self {
            head_id: outcome.head_id.clone(),
            include_notes: outcome.head.profile.include_notes,
            task_count: tasks.clone().count(),
            memory_count: memories.clone().count(),
            tasks: tasks.take(Self::SAMPLE).collect(),
            memories: memories.take(Self::SAMPLE).cloned().collect(),
            deferred: None,
        }
    }
}

fn write_import_report(
    output: &mut impl fmt::Write,
    commit: &str,
    task_count: usize,
    memory_count: usize,
    tasks: &[WorkId],
    memories: &[String],
) -> fmt::Result {
    writeln!(
        output,
        "SQLite recorded data commit {commit}. Applied {task_count} {} and {memory_count} {}.",
        if task_count == 1 { "task" } else { "tasks" },
        if memory_count == 1 {
            "memory"
        } else {
            "memories"
        }
    )?;
    for task in tasks.iter().take(ImportSummary::SAMPLE) {
        writeln!(output, "task {}", task.0)?;
    }
    for key in memories.iter().take(ImportSummary::SAMPLE) {
        writeln!(output, "memory {}", super::terminal_error_line(key))?;
    }
    if task_count > ImportSummary::SAMPLE || memory_count > ImportSummary::SAMPLE {
        writeln!(
            output,
            "Showing the first {} entries of each kind.",
            ImportSummary::SAMPLE
        )?;
    }
    Ok(())
}

struct SyncEnrollment {
    basis: directory::FolderBasis,
    profile: ExportProfile,
    recorded: RecordedSyncBasis,
}

struct RecordedSyncBasis {
    head_id: crate::ObjectId,
    commit: Option<String>,
    last_import: Option<String>,
    pending: Vec<WorkId>,
}

impl RecordedSyncBasis {
    // Export advances the comparison commit but preserves the last import
    // and its pending IDs. A pending file added since that import keeps the
    // exported graph valid. The incoming side still supplies its contents.
    fn pending_additions(
        &self,
        repo: &Path,
        project: &crate::ProjectId,
        tip: &str,
    ) -> Result<BTreeSet<WorkId>> {
        let Some(source) = self.last_import.as_deref().filter(|source| *source != tip) else {
            return Ok(BTreeSet::new());
        };
        let absent = git::absent_task_ids(repo, project, source, &self.pending)?;
        let ids = absent.iter().copied().collect::<Vec<_>>();
        let missing = git::absent_task_ids(repo, project, tip, &ids)?;
        Ok(absent.difference(&missing).copied().collect())
    }

    fn removal_paths(
        &self,
        repo: &Path,
        project: &crate::ProjectId,
        tip: &str,
    ) -> Result<BTreeSet<String>> {
        let mut paths = match self.commit.as_deref() {
            Some(base) if base != tip => task_delta_paths(repo, base, tip, "--diff-filter=D")?,
            _ => BTreeSet::new(),
        };
        paths.extend(
            git::absent_task_ids(repo, project, tip, &self.pending)?
                .into_iter()
                .map(|id| format!(".engram/tasks/{}.json", id.0)),
        );
        Ok(paths)
    }
}

enum ExportImport<'a> {
    RetryHolds(&'a mut Vec<TaskSyncTaskResult>),
    DeferUntilMerge {
        head: &'a crate::ObjectId,
        incoming: &'a str,
        planning: &'a mut PendingPlanning,
    },
}

// Pending tasks at an admitted tip still need an exact head fence. Only
// a gap between SQLite and Git lacks an agreed parent for an editable merge.
#[derive(Clone, Copy)]
enum MergeBasis<'a> {
    Ordinary {
        held: &'a [TaskSyncTaskResult],
        recovering_conflict: bool,
    },
    Pending(
        &'a crate::ObjectId,
        &'a BTreeSet<WorkId>,
        &'a [ReleasedTask],
    ),
    Replay(&'a crate::ObjectId),
}

impl<'a> MergeBasis<'a> {
    fn expected_head(self) -> Option<&'a crate::ObjectId> {
        match self {
            Self::Ordinary { .. } => None,
            Self::Pending(id, ..) | Self::Replay(id) => Some(id),
        }
    }

    fn unchanged_holds(
        self,
        repo: &Path,
        before: &str,
        after: &str,
    ) -> Result<Option<BTreeSet<WorkId>>> {
        match self {
            Self::Ordinary { held, .. } => {
                unchanged_held_tasks(repo, before, after, held).map(Some)
            }
            Self::Pending(..) | Self::Replay(_) => Ok(None),
        }
    }
}

enum PrefetchedRemote {
    Unfetched,
    Fetched(Option<String>),
}

const DROPPED_MEMORY_PROFILE: &str =
    "the data history drops its memory profile. Restore the profile before syncing";

/// Format the local unattached sync reference for `branch`.
#[must_use]
pub(crate) fn sync_ref_name(branch: &str) -> String {
    format!("refs/engram/data/{branch}")
}

/// Fence the attached branch and private tip together under the SQLite
/// writer when importing removals. A replay with no new merge only
/// verifies the private tip. It can retire IDs just like a new merge.
pub(super) fn commit_sync_tip(
    repo: &Path,
    sync_ref: &str,
    expected: &str,
    target: &str,
    removes_tasks: bool,
) -> Result<()> {
    let private = if expected == target {
        RefTxOp::Verify {
            reference: sync_ref,
            oid: expected,
        }
    } else {
        RefTxOp::Update {
            reference: sync_ref,
            old_oid: expected,
            new_oid: target,
        }
    };
    if !removes_tasks {
        return atomic_sync_ref_tx_sync(repo, &[private]);
    }
    let branch = sync_ref
        .strip_prefix("refs/engram/data/")
        .context("invalid private sync ref")?;
    let reference = format!("refs/heads/{branch}");
    let tip = data_worktree::resolve_ref_oid_sync(repo, &reference)?;
    let checkout = if let Some(oid) = tip.as_deref() {
        ensure!(
            data_worktree::is_ancestor_sync(repo, oid, target)?,
            "legacy data branch {reference} ({oid}) has commits outside {target}. Preserve both commits and reconcile the legacy changes before retrying sync"
        );
        RefTxOp::Verify {
            reference: &reference,
            oid,
        }
    } else {
        RefTxOp::VerifyMissing {
            reference: &reference,
            oid_len: target.len(),
        }
    };
    atomic_sync_ref_tx_sync(repo, &[checkout, private])
        .context("legacy data branch or sync ref changed before task retirement. Retry sync")
}

/// Explicit CLI inputs used only to print recovery commands. Never saved
/// with the conflict or used to authorize the current operation.
#[derive(Clone, Debug, Default)]
pub struct SyncCliInvocation {
    pub home: Option<std::path::PathBuf>,
    pub project_file: Option<std::path::PathBuf>,
    pub actor_id: Option<String>,
    pub session_id: Option<String>,
    pub actor_context: Option<String>,
    pub source_skill: Option<String>,
}

/// Parameters for an ordinary sync.
pub struct FolderSyncOptions<'a> {
    pub remote: &'a str,
    pub branch: &'a str,
    pub origin_machine: Option<&'a str>,
    pub no_push: bool,
    pub require_full_apply: bool,
    pub include_memories: bool,
    pub conflict_action: SyncConflictAction<'a>,
}

/// A local edit withheld because its dependency is still pending.
#[derive(Debug, Serialize)]
pub struct WithheldTask {
    pub task: WorkId,
    pub blocked_by: WorkId,
}

/// A previous invocation's committed import, verified against its SQLite
/// head. Only identifiers and totals belong in the public receipt.
#[derive(Debug, Serialize)]
pub struct PriorSyncImport {
    pub commit: String,
    pub task_count: usize,
    pub memory_count: usize,
    pub tasks: Vec<WorkId>,
    pub memories: Vec<String>,
}

impl fmt::Display for PriorSyncImport {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_import_report(
            output,
            &self.commit,
            self.task_count,
            self.memory_count,
            &self.tasks,
            &self.memories,
        )
    }
}

/// Terminal observation of an ordinary sync.
#[derive(Debug, Serialize)]
#[serde(remote = "Self")]
pub struct FolderSyncReceipt {
    pub local_head: String,
    pub remote_head: Option<String>,
    /// Whether this invocation confirmed a push. A prior unresolved
    /// dispatch is reported separately and has no wire-level boolean.
    #[serde(skip)]
    pub pushed: bool,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub publication_status: Option<PublicationStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prior_imports: Vec<PriorSyncImport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_tasks: Vec<TaskSyncTaskResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld_memories: Vec<WithheldKey>,
    /// Local edits still owed because they depend on a pending selection.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld_tasks: Vec<WithheldTask>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_notice: Option<String>,
    /// Earlier local deferral and push attempts, separate from the final holds.
    #[serde(skip)]
    pub retry_notice: Option<String>,
}

impl Serialize for FolderSyncReceipt {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Receipt<'a> {
            #[serde(flatten, serialize_with = "FolderSyncReceipt::serialize")]
            fields: &'a FolderSyncReceipt,
            #[serde(skip_serializing_if = "Option::is_none")]
            pushed: Option<bool>,
        }

        let known = self
            .publication_status
            .as_ref()
            .is_none_or(|status| status.publication != SyncPublication::Indeterminate);
        Receipt {
            fields: self,
            pushed: known.then_some(self.pushed),
        }
        .serialize(serializer)
    }
}

/// Verified imports that preceded a later outcome in the same sync sequence.
#[derive(Debug, Default)]
pub struct CommittedSyncImports {
    details: String,
    deferred: Vec<DeferredReport>,
    task_count: usize,
    memory_count: usize,
    counts_incomplete: bool,
}

impl CommittedSyncImports {
    // On success the final receipt covers the current holds and publication.
    // Retain the attempt history only if an earlier push led to a retry.
    fn retry_notice(&mut self) -> Option<String> {
        if !self.deferred.iter().any(|report| {
            report
                .attempts
                .iter()
                .any(|attempt| attempt.publication != "pushed")
        }) {
            return None;
        }
        let mut notice = String::new();
        for report in &mut self.deferred {
            // The retry can discover the tip is already published.
            report.pending_candidate = None;
            if !notice.is_empty() {
                notice.push_str(". ");
            }
            let _ = write!(notice, "{report}");
        }
        Some(notice)
    }

    /// Report held task IDs and publication separately from applied counts.
    ///
    /// # Errors
    /// Returns an output write error.
    pub fn write_counts(&self, output: &mut impl io::Write) -> io::Result<()> {
        for report in &self.deferred {
            writeln!(output, "{report}")?;
        }
        if !self.details.is_empty() {
            writeln!(
                output,
                "earlier_application=committed earlier_applied_tasks={} earlier_applied_memories={} earlier_counts_complete={}",
                self.task_count, self.memory_count, !self.counts_incomplete,
            )?;
        }
        Ok(())
    }
}

impl fmt::Display for CommittedSyncImports {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, report) in self.deferred.iter().enumerate() {
            if index != 0 {
                formatter.write_str(". ")?;
            }
            write!(formatter, "{report}")?;
        }
        if !self.deferred.is_empty() && !self.details.is_empty() {
            formatter.write_str(". ")?;
        }
        formatter.write_str(&self.details)
    }
}

/// An isolated Git merge conflict prepared for text resolution outside any
/// shared checkout.
pub struct FolderGitConflict {
    state: SyncConflictState,
    tasks: Vec<git::GitTaskConflict>,
    validation_detail: Option<String>,
    prior_imports: CommittedSyncImports,
}

impl fmt::Debug for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FolderGitConflict")
            .field("conflict_id", &self.state.conflict_id)
            .field("conflict_worktree", &self.state.conflict_worktree)
            .field("remote", &self.state.remote)
            .field("branch", &self.state.branch)
            .field("no_push", &self.state.no_push)
            .field("local_parent", &self.state.local_parent)
            .field("incoming_parent", &self.state.incoming_parent)
            .field("task_count", &self.tasks.len())
            .field("validation_detail", &self.validation_detail)
            .finish()
    }
}

impl fmt::Display for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.prior_imports)?;
        if !self.prior_imports.deferred.is_empty() && self.prior_imports.details.is_empty() {
            formatter.write_str(". ")?;
        }
        let dir = crate::terminal_error_command(
            &self
                .state
                .conflict_worktree
                .join(".engram")
                .display()
                .to_string(),
        );
        let resolve_cmd = self.state.resolve_command(false);
        let abort_keep_cmd = self.state.abort_command(false);
        let abort_discard_cmd = self.state.abort_command(true);
        if let Some(refusal) = self.completion_refusal() {
            return write!(
                formatter,
                "sync refused task={} stage={} code=unsupported_fields field=completion. Edit that task under {dir} and resume with `{resolve_cmd}`. To cancel, keep your edits with `{abort_keep_cmd}` or discard them with `{abort_discard_cmd}`.",
                refusal.task.0, refusal.stage,
            );
        }
        if let Some(detail) = &self.validation_detail {
            write!(
                formatter,
                "the merged data tree failed validation ({}); edit the files under {dir} and resume with `{resolve_cmd}` (or cancel with `{abort_keep_cmd}` or `{abort_discard_cmd}`).",
                super::terminal_error_line(detail),
            )?;
        } else {
            write!(
                formatter,
                "the data merge has conflicts. Edit the isolated sync conflict files under {dir} and resume with `{resolve_cmd}` (or cancel with `{abort_keep_cmd}` or `{abort_discard_cmd}`)."
            )?;
        }
        for path in &self.state.conflicted_paths {
            write!(formatter, " edit={}", crate::terminal_error_command(path))?;
        }
        if self.state.conflicted_path_count > self.state.conflicted_paths.len() {
            write!(
                formatter,
                " ({} conflicted paths in total)",
                self.state.conflicted_path_count
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for FolderGitConflict {}

impl FolderGitConflict {
    #[must_use]
    pub fn earlier_imports(&self) -> &CommittedSyncImports {
        &self.prior_imports
    }

    /// A completion-field refusal recorded when opening this conflict.
    #[must_use]
    pub fn completion_refusal(&self) -> Option<CompletionImportRefusal> {
        self.state.comparison.as_ref().and_then(|comparison| {
            comparison
                .unsupported_completion_task
                .map(|task| CompletionImportRefusal {
                    task,
                    stage: if self.state.fast_forward_refusal() {
                        CompletionImportStage::FastForward
                    } else {
                        CompletionImportStage::Merge
                    },
                    other_unapplied_tasks: comparison.other_unapplied_tasks.unwrap_or_default(),
                })
        })
    }

    #[must_use]
    pub fn conflict_id(&self) -> &str {
        &self.state.conflict_id
    }

    #[must_use]
    pub fn resolution_command(&self) -> String {
        self.state.resolve_command(false)
    }

    #[must_use]
    pub fn conflict_worktree(&self) -> &Path {
        &self.state.conflict_worktree
    }

    #[must_use]
    pub fn local_parent(&self) -> &str {
        &self.state.local_parent
    }

    #[must_use]
    pub fn incoming_parent(&self) -> &str {
        &self.state.incoming_parent
    }

    /// Transfer the operands and validation detail to the file output.
    /// The remaining diagnostic reports paths and recovery commands even
    /// if the caller cannot write the directory.
    pub fn move_comparisons_to(&mut self, output: &mut TaskComparisonOutput) {
        output.git_conflicts = Some(std::mem::take(&mut self.tasks));
        if let Some(detail) = &mut self.validation_detail {
            output.validation_detail = Some(std::mem::replace(
                detail,
                "see validation.json in the comparison output".to_owned(),
            ));
        }
    }

    /// Stream unmerged stages or validation inputs as a single metadata-only
    /// JSON array for inline terminal output (`task` +
    /// `operands_omitted: "metadata_only"` recursively across nested `held`),
    /// with zero task document content; exact operands remain in isolated
    /// conflict files and explicit `--comparison-dir` output.
    ///
    /// # Errors
    /// Returns serialization or output errors.
    pub fn write_json(&self, output: impl io::Write) -> serde_json::Result<()> {
        let terminal: Vec<_> = self
            .tasks
            .iter()
            .map(git::GitTaskConflict::for_terminal_json)
            .collect();
        terminal.serialize(&mut serde_json::Serializer::with_formatter(
            output,
            TerminalConflictJson,
        ))
    }
}

/// Keep Unicode and DEL escapes without allocating an expanded stage or
/// replacing ordinary spaces. The JSON serializer emits the other escapes.
struct TerminalConflictJson;

impl serde_json::ser::Formatter for TerminalConflictJson {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        output: &mut W,
        text: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (index, character) in text.char_indices() {
            if character.is_ascii_graphic() || character == ' ' {
                continue;
            }
            output.write_all(&text.as_bytes()[start..index])?;
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(output, "\\u{unit:04x}")?;
            }
            start = index + character.len_utf8();
        }
        output.write_all(&text.as_bytes()[start..])
    }
}

impl LocalWorkService {
    /// Export and reconcile an enrolled sync branch via ref-only CAS, then
    /// publish by fast-forward push to the remote data branch.
    ///
    /// # Errors
    /// Refuses an unenrolled host, legacy migration with uncommitted work,
    /// diverged legacy branch, an open conflict, an import blocked by anything
    /// other than retained planning holds, a Git conflict or failed publication.
    pub async fn sync_task_folder(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
    ) -> Result<FolderSyncReceipt> {
        self.sync_task_folder_with_comparisons(marker, options, on_retirement, None)
            .await
    }

    /// Sync and collect typed task comparisons for a selected output directory.
    ///
    /// # Errors
    /// Refuses an unusable output directory and the same conflicts and
    /// publication failures as an ordinary sync.
    pub async fn sync_task_folder_with_comparisons(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<FolderSyncReceipt> {
        self.sync_task_folder_from_cli(
            marker,
            options,
            on_retirement,
            comparisons,
            &SyncCliInvocation::default(),
            false,
        )
        .await
    }

    /// Use the caller's explicit CLI store selectors in recovery commands.
    /// These paths affect only the diagnostic, never store selection.
    ///
    /// # Errors
    /// Returns the same failures as `sync_task_folder_with_comparisons`.
    pub async fn sync_task_folder_from_cli(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
        mut comparisons: Option<&mut TaskComparisonOutput>,
        selectors: &SyncCliInvocation,
        json: bool,
    ) -> Result<FolderSyncReceipt> {
        let mut progress = SyncProgress::new(on_retirement);
        progress.status = options.require_full_apply.then(PublicationStatus::default);
        let mut invocation = sync_invocation(selectors, json);
        if let Some(output) = &comparisons {
            let mut arg = std::ffi::OsString::from("--comparison-dir=");
            arg.push(output.next_directory());
            invocation.push(arg);
        }
        self.sync_with_progress(
            marker,
            options,
            &mut progress,
            comparisons.as_deref_mut(),
            &mut invocation,
        )
        .await
        .map_err(|mut error| {
            // The conflict and completion renderers consume earlier imports
            // directly, without printing the outer error chain.
            if let Some(conflict) = error.downcast_mut::<FolderGitConflict>() {
                conflict.state.invocation = invocation;
                conflict.prior_imports = progress.applied;
            } else {
                // Cover failures before a ticket exists as well as edited
                // files, pinned plans and the follow-up exchange.
                if let Some(output) = comparisons {
                    if let Some(pair) = error.downcast_ref::<MemoryComparison>() {
                        progress.comparison_failed(&pair.local, &pair.incoming);
                    }
                    if let Some(recovery) = progress.private_recovery {
                        error = private_sync_error(&error, output, &recovery);
                    }
                }
                if !progress.applied.details.is_empty() || !progress.applied.deferred.is_empty() {
                    error = error.context(progress.applied);
                }
            }
            match progress.status {
                Some(status) => error.context(status),
                None => error,
            }
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn sync_with_progress(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        mut comparisons: Option<&mut TaskComparisonOutput>,
        invocation: &mut Vec<std::ffi::OsString>,
    ) -> Result<FolderSyncReceipt> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        self.validate_read_attribution(Utc::now())?;

        let (code_checkout, common_git_dir) = resolve_sync_repository(marker, &self.project_id)?;
        check_sync_branch_name(&code_checkout, options.branch)?;
        let legacy_checkout = code_checkout.join(data_worktree::DIRECTORY_NAME);
        if let Some(output) = comparisons.as_deref_mut() {
            output.validate_destination(&legacy_checkout)?;
            output.validate_destination(&code_checkout.join(CONFLICTS_DIR_NAME))?;
        }

        let sync_ref = sync_ref_name(options.branch);
        let legacy_ref = format!("refs/heads/{}", options.branch);
        // Reject case-aliased loose refs on case-insensitive filesystems BEFORE
        // selecting this branch's coordination lock or conflict state.
        data_worktree::verify_exact_case_loose_ref(&common_git_dir, &sync_ref)?;
        data_worktree::verify_exact_case_loose_ref(&common_git_dir, &legacy_ref)?;

        let _sync_lock = acquire_sync_lock(&common_git_dir, &self.project_id, options.branch)?;

        progress.guard = Guard::open(
            self,
            &code_checkout,
            &common_git_dir,
            options,
            &mut progress.status,
        )
        .await?;
        if progress.guard.is_some() {
            invocation.push("--require-full-apply".into());
        }
        let journal = ImportJournal::new(
            &common_git_dir,
            &self.project_id,
            options.branch,
            &self.folder_write_owner()?,
        );

        // Handle explicit `--abort-conflict` before touching remote or running sync.
        if let SyncConflictAction::Abort { id, mode } = options.conflict_action {
            let mut state = load_conflict_state(
                &code_checkout,
                &common_git_dir,
                &self.project_id,
                options.branch,
            )?
            .context("no open sync conflict is recorded for this project and branch")?;
            state.invocation = invocation.to_owned();
            state.no_push |= options.no_push;
            ensure!(
                state.conflict_id == id,
                "open conflict id is {}, not {id}",
                state.conflict_id
            );
            // A crash can leave only the private ref advanced. Explicit
            // keep-files cancellation can release this exact plan, never
            // a successor or a resolution already imported into SQLite.
            if mode == super::AbortConflictMode::KeepFiles
                && matches!(
                    state.phase,
                    ConflictPhase::Publishing | ConflictPhase::PublishedAwaitingImport
                )
                && let Some(planned) = &state.planned_merge_oid
                && resolve_ref_oid(&code_checkout, &sync_ref).await?.as_ref() == Some(planned)
            {
                ensure_direct_ref_in(&code_checkout, &sync_ref).await?;
                let pin = super::task_sync_conflict::conflict_planned_pin_ref(
                    &self.project_id,
                    options.branch,
                    id,
                );
                let profile = ExportProfile {
                    include_notes: state.include_notes,
                    origin_machine: None,
                };
                // Earlier records have neither the initial index nor a
                // publication head. Capture the current ID only for those
                // plans. The writer must still prove both that exact ID
                // and Committed(local_parent) through the ref transaction.
                let head_id = match &state.publication_head {
                    Some(saved) => saved.clone(),
                    None if state.initial_task_changes.is_none() => {
                        self.task_sync_folder_head(&profile, Utc::now())?
                            .context("missing SQLite basis for the interrupted resolution")?
                            .0
                    }
                    None => bail!("missing publication head for conflict {id}"),
                };
                self.lock_store_at(Utc::now())?
                    .with_folder_import_basis(
                        &self.project_id,
                        &profile,
                        &head_id,
                        state.import_parent(),
                        state.publication_head.is_some(),
                        |confirmed| {
                            let mut ops = vec![
                                RefTxOp::Verify { reference: &pin, oid: planned },
                                RefTxOp::Update {
                                    reference: &sync_ref,
                                    old_oid: planned,
                                    new_oid: state.import_parent(),
                                },
                            ];
                            // A later confirmed export must still be on the
                            // attached branch, independently of this plan.
                            let checkout;
                            if confirmed != state.import_parent() {
                                checkout = data_worktree::resolve_ref_oid_sync(&code_checkout, &legacy_ref)?
                                    .context("the branch holding the later manual export is missing")?;
                                ensure!(
                                    data_worktree::is_ancestor_sync(&code_checkout, state.import_parent(), confirmed)?
                                        && data_worktree::is_ancestor_sync(&code_checkout, confirmed, &checkout)?
                                        && !data_worktree::is_ancestor_sync(&code_checkout, planned, &checkout)?,
                                    "cannot separate the confirmed manual export from the interrupted plan"
                                );
                                ops.push(RefTxOp::Verify { reference: &legacy_ref, oid: &checkout });
                            }
                            atomic_sync_ref_tx_sync(&code_checkout, &ops)
                        },
                    )
                    .with_context(|| {
                        format!(
                            "conflict {id} was already published as {planned}. If SQLite imported it, resume with `{}`. Otherwise preserve your files and check the changed basis before retrying",
                            state.resolve_command(false)
                        )
                    })?;
            }
            let notice =
                abort_isolated_conflict(&code_checkout, &common_git_dir, &state, mode).await?;
            let local_head = resolve_ref_oid(&code_checkout, &sync_ref)
                .await?
                .unwrap_or_else(|| state.local_parent.clone());
            journal.clear()?;
            return Ok(FolderSyncReceipt {
                local_head,
                remote_head: None,
                pushed: false,
                publication_status: progress.status.take(),
                prior_imports: Vec::new(),
                held_tasks: Vec::new(),
                withheld_memories: Vec::new(),
                withheld_tasks: Vec::new(),
                conflict_notice: notice,
                retry_notice: None,
            });
        }

        let mut receipts = journal.read()?;
        // A proposed import may have advanced just Git, or both Git and
        // SQLite with a released overlap still pending. Strip the hint
        // before carrying verified receipts into later conflict records.
        let deferred = receipts.last_mut().and_then(|(commit, summary)| {
            let (previous, plan) = summary.deferred.take()?;
            Some((commit.clone(), previous, summary.head_id.clone(), plan))
        });
        if !receipts.is_empty() {
            progress.applied.counts_incomplete |= receipts.len() >= ImportSummary::MAX_RECEIPTS;
            let store = self.read_store_at(Utc::now())?;
            // Up to one provisional entry beyond the verified window.
            for (commit, summary) in receipts.into_iter().take(ImportSummary::MAX_RECEIPTS + 1) {
                if store.recorded_sync_import(
                    &self.project_id,
                    summary.include_notes,
                    &summary.head_id,
                    &commit,
                )? {
                    progress.record_import(&commit, summary);
                }
            }
        }
        progress.journal = Some(journal);

        // Reject tampered symbolic sync refs before reading or recovering
        // pending conflict/export state against `sync_ref`.
        ensure_direct_ref_in(&code_checkout, &sync_ref).await?;

        // Load and validate any open conflict record BEFORE legacy descendant
        // adoption or export recovery so remote/no-push/action mismatches fail
        // closed without mutating `sync_ref`, and unresolved conflicts defer
        // legacy adoption rather than moving `sync_ref` away from `local_parent`.
        let mut existing_conflict = load_conflict_state(
            &code_checkout,
            &common_git_dir,
            &self.project_id,
            options.branch,
        )?;
        if let Some(state) = &mut existing_conflict {
            state.invocation = invocation.to_owned();
            // Opening can be durable before the first diagnostic reaches
            // the caller. An export may have advanced the head since then.
            if !state.opening.receipts.is_empty() {
                progress.applied.counts_incomplete |=
                    state.opening.receipts.len() >= ImportSummary::MAX_RECEIPTS;
                let store = self.read_store_at(Utc::now())?;
                for (commit, summary) in state
                    .opening
                    .receipts
                    .iter()
                    .take(ImportSummary::MAX_RECEIPTS)
                {
                    if store.recorded_sync_import(
                        &self.project_id,
                        state.include_notes,
                        &summary.head_id,
                        commit,
                    )? {
                        progress.record_import(commit, summary.clone());
                    }
                }
            }
            // A saved plan can precede SQLite COMMIT. Check its exact import
            // record before attributing any progress to a previous invocation.
            if let (Some(planned), Some(summary)) =
                (&state.planned_merge_oid, &state.planned_import)
                && self.read_store_at(Utc::now())?.recorded_sync_import(
                    &self.project_id,
                    state.include_notes,
                    &summary.head_id,
                    planned,
                )?
            {
                progress.record_import(planned, summary.clone());
            } else if let (Some(planned), None) = (&state.planned_merge_oid, &state.planned_import)
            {
                // Older plans have no per-item receipt. Report only what
                // the recorded basis proves, even on an early mode refusal.
                let now = Utc::now();
                let profile = ExportProfile {
                    include_notes: state.include_notes,
                    origin_machine: None,
                };
                if let Some((_, head)) = self.task_sync_folder_head(&profile, now)?
                    && let Some(source) = self.folder_import_source(&head, now)?
                    && (source.commit == *planned
                        || (commit_exists_in(&code_checkout, planned).await?
                            && commit_exists_in(&code_checkout, &source.commit).await?
                            && is_ancestor_in(&code_checkout, planned, &source.commit).await?))
                {
                    let _ = writeln!(
                        progress.applied.details,
                        "SQLite basis {} includes resolution {planned}. The earlier version did not retain item counts.",
                        source.commit
                    );
                    progress.applied.counts_incomplete = true;
                }
            }
        }
        // Snapshot only the verified, deduplicated window from earlier
        // invocations. New imports can replace its entries during this run.
        let prior_imports = progress
            .opening
            .receipts
            .iter()
            .map(|(commit, summary)| PriorSyncImport {
                commit: commit.clone(),
                task_count: summary.task_count,
                memory_count: summary.memory_count,
                tasks: summary
                    .tasks
                    .iter()
                    .take(ImportSummary::SAMPLE)
                    .copied()
                    .collect(),
                memories: summary
                    .memories
                    .iter()
                    .take(ImportSummary::SAMPLE)
                    .cloned()
                    .collect(),
            })
            .collect();
        // Validate remote configuration after reading prior progress,
        // BEFORE export-intent recovery, legacy migration/adoption, or conflict
        // resolution can mutate any ref, SQLite state, or conflict record.
        progress.opening.target = Route::initial_target(&code_checkout, options.remote).await?;

        match (options.conflict_action, existing_conflict.as_ref()) {
            (SyncConflictAction::Resolve(id), None) => {
                bail!("no open sync conflict {id} is recorded for this project and branch");
            }
            (SyncConflictAction::Resolve(id), Some(state)) => {
                ensure!(
                    state.conflict_id == id,
                    "open conflict id is {}, not {id}",
                    state.conflict_id
                );
                let resolve_cmd = state.resolve_command(options.no_push);
                let abort_keep_cmd = state.abort_command(false);
                ensure!(
                    options.remote == state.remote,
                    "open conflict {} is bound to remote {}, not {}; rerun with `{resolve_cmd}`",
                    state.conflict_id,
                    crate::terminal_error_command(&state.remote),
                    crate::terminal_error_command(options.remote),
                );
                state.require_resume_profile(options)?;
                ensure!(
                    !state.no_push || options.no_push,
                    "open conflict {} is bound to `--no-push` (opened or resolved prepare-only); rerun with `{resolve_cmd}` so resolution stays prepare-only, or cancel with `{abort_keep_cmd}`",
                    state.conflict_id,
                );
            }
            (SyncConflictAction::None, Some(state)) => {
                let already_published = matches!(
                    state.phase,
                    ConflictPhase::Publishing | ConflictPhase::PublishedAwaitingImport
                ) && state.planned_merge_oid.is_some();
                let resolve_cmd = state.resolve_command(options.no_push);
                let abort_keep_cmd = state.abort_command(false);
                let abort_discard_cmd = state.abort_command(true);
                if already_published {
                    state.require_resume_profile(options)?;
                    ensure!(
                        options.remote == state.remote,
                        "published conflict {} is bound to remote {}, not {}; rerun with `{resolve_cmd}` to finish recovery",
                        state.conflict_id,
                        crate::terminal_error_command(&state.remote),
                        crate::terminal_error_command(options.remote),
                    );
                    ensure!(
                        !state.no_push || options.no_push,
                        "published conflict {} is bound to `--no-push` (opened or resolved prepare-only); rerun with `{resolve_cmd}` so recovery does not push unexpectedly",
                        state.conflict_id,
                    );
                } else if state.phase == ConflictPhase::Opening {
                    bail!(
                        "an isolated sync conflict ({}) did not finish materializing at {} (local_parent={}, incoming_parent={}); inspect any partial files, cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`), then rerun sync",
                        state.conflict_id,
                        crate::terminal_error_command(
                            &state.conflict_worktree.display().to_string()
                        ),
                        state.local_parent,
                        state.incoming_parent,
                    );
                } else {
                    ensure!(
                        options.remote == state.remote,
                        "open conflict {} is bound to remote {}. Resume with `{resolve_cmd}`",
                        state.conflict_id,
                        crate::terminal_error_command(&state.remote)
                    );
                    state.require_resume_profile(options)?;
                }
            }
            (SyncConflictAction::None, None) => {}
            (SyncConflictAction::Abort { .. }, _) => unreachable!(),
        }

        if let Some(guard) = &mut progress.guard {
            guard
                .activate(
                    &code_checkout,
                    &common_git_dir,
                    options,
                    existing_conflict.as_ref(),
                    progress
                        .status
                        .as_mut()
                        .context("missing strict sync status")?,
                )
                .await?;
        }

        let mut verified_memory_tree: Option<(Option<String>, u64)> = None;
        let mut first_fetch = PrefetchedRemote::Unfetched;
        let mut admitted: Option<(String, String)> = None;
        let mut validated_sync = None;
        let mut sync_tip = if let Some(state) = &mut existing_conflict {
            // While an unresolved or awaiting-import conflict owns `sync_ref`,
            // defer legacy descendant adoption so `sync_ref` stays pinned at
            // `state.local_parent` until conflict resolution or recovery closes.
            let tip = resolve_ref_oid(&code_checkout, &sync_ref)
                .await?
                .context("sync reference missing while resolving or recovering an open conflict")?;
            let validated = self.validate_sync_enrollment_and_profile(
                &code_checkout,
                &tip,
                options.origin_machine,
            )?;
            // Once the destination and profile match, a stronger disclosure
            // hold must survive even a failed edit check or offline fetch.
            if ((options.no_push && !state.no_push)
                || options.include_memories != state.include_memories
                || options.origin_machine != state.origin_machine.as_deref())
                && state.phase != ConflictPhase::Opening
            {
                state.no_push |= options.no_push;
                state.include_memories = options.include_memories;
                state.origin_machine = options.origin_machine.map(str::to_owned);
                super::task_sync_conflict::save_conflict_state_atomic(&common_git_dir, state)?;
            }
            if comparisons.is_some() {
                progress.private_recovery = Some(PrivateRecovery::Resolution(format!(
                    "Conflict {}. Retry with `{}` or preserve the edits and cancel with `{}`",
                    state.conflict_id,
                    state.resolve_command(options.no_push),
                    state.abort_command(false),
                )));
            }
            if matches!(options.conflict_action, SyncConflictAction::None)
                && (state.phase == ConflictPhase::Open
                    || (state.phase == ConflictPhase::Publishing
                        && state.planned_merge_oid.is_some()
                        && tip == state.import_parent()))
            {
                let resolve_cmd = state.resolve_command(options.no_push);
                let abort_keep_cmd = state.abort_command(false);
                let abort_discard_cmd = state.abort_command(true);
                if let Some(comparison) = &state.comparison {
                    let (tasks, validation_detail) = Box::pin(retry_comparison(
                        &code_checkout, &common_git_dir, state, comparison,
                    )).await.with_context(|| format!(
                        "could not reconstruct isolated sync conflict {}. Keep the edited files and retry or cancel with {abort_keep_cmd}",
                        state.conflict_id
                    ))?;
                    return Err(FolderGitConflict {
                        state: state.clone(),
                        tasks,
                        validation_detail,
                        prior_imports: CommittedSyncImports::default(),
                    }
                    .into());
                }
                // Earlier records lack the scratch operand provenance.
                bail!(
                    "an isolated sync conflict ({}) is open at {} (local_parent={}, incoming_parent={}); resolve the files and run `{resolve_cmd}` or cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`)",
                    state.conflict_id,
                    crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
                    state.local_parent,
                    state.incoming_parent,
                );
            }
            let recovered_intent = self
                .recover_pending_export_intent(
                    &code_checkout,
                    &common_git_dir,
                    options.branch,
                    &sync_ref,
                    &tip,
                )
                .await?;
            if !recovered_intent {
                validated_sync = Some((tip.clone(), validated));
            }
            tip
        } else {
            // If `sync_ref` already exists, validate enrollment and
            // `--origin-machine` BEFORE recovering any pending write-ahead
            // export intent or running legacy-branch descendant admission.
            let existing_sync_tip = resolve_ref_oid(&code_checkout, &sync_ref).await?;
            if let Some(ref existing_tip) = existing_sync_tip {
                let validated = self.validate_sync_enrollment_and_profile(
                    &code_checkout,
                    existing_tip,
                    options.origin_machine,
                )?;
                let recovered_intent = self
                    .recover_pending_export_intent(
                        &code_checkout,
                        &common_git_dir,
                        options.branch,
                        &sync_ref,
                        existing_tip,
                    )
                    .await?;
                if !recovered_intent {
                    validated_sync = Some((existing_tip.clone(), validated));
                }
            }

            // First-time migration from `refs/heads/<branch>` -> `refs/engram/data/<branch>`
            // and ongoing legacy-branch divergence guard. Enrollment and
            // `--origin-machine` are validated on the candidate commit before
            // any ref transaction mutates `sync_ref`.
            let (tip, recovered_legacy) = Box::pin(self.admit_or_migrate_sync_ref(
                marker,
                &code_checkout,
                &common_git_dir,
                &legacy_checkout,
                options,
                &sync_ref,
                &legacy_ref,
                existing_sync_tip,
                progress,
                comparisons.as_deref_mut(),
                &mut verified_memory_tree,
                &mut first_fetch,
                &mut admitted,
            ))
            .await?;

            // Clean up or finish any export intent against the admitted `sync_tip`
            // (for example after first-time migration or if `sync_tip` advanced).
            let recovered_intent_after = self
                .recover_pending_export_intent(
                    &code_checkout,
                    &common_git_dir,
                    options.branch,
                    &sync_ref,
                    &tip,
                )
                .await?;
            if recovered_legacy || recovered_intent_after {
                validated_sync = None;
            }
            tip
        };

        let mut conflict_notice: Option<String> = None;
        let mut pending_conflict_cleanup: Option<SyncConflictState> = None;
        let export_intent_present =
            has_export_intent(&common_git_dir, &self.project_id, options.branch)?;
        sweep_unreferenced_conflict_staging_and_pins(
            &code_checkout,
            &common_git_dir,
            &self.project_id,
            options.branch,
            existing_conflict
                .as_ref()
                .map(|state| state.conflict_id.as_str()),
            export_intent_present,
        )
        .await?;

        let SyncEnrollment {
            mut basis,
            profile,
            recorded: enrolled,
        } = match validated_sync {
            Some((validated_tip, pair)) if validated_tip == sync_tip => pair,
            _ => self.validate_sync_enrollment_and_profile(
                &code_checkout,
                &sync_tip,
                options.origin_machine,
            )?,
        };
        // An open conflict owns its own cut. Otherwise only the exact
        // private commit and either side of its SQLite transaction can
        // reuse the plan. The writer still checks continuity, later edits
        // and the incoming paths before validating the native graph.
        if existing_conflict.is_none()
            && let Some((commit, previous, proposed, plan)) = deferred
            && commit == sync_tip
            && (enrolled.head_id == previous || enrolled.head_id == proposed)
        {
            progress.opening.deferred = Some(plan);
        }
        let sync_tip_before_conflict = sync_tip.clone();
        let mut conflict_already_imported = false;
        let mut cached_memories: Option<(
            String,
            std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        )> = None;

        if let Some(mut state) = existing_conflict {
            let abort_keep_cmd = state.abort_command(false);
            let landed = if let Some(plan) = &state.planned_merge_oid {
                sync_tip == *plan
                    || (commit_exists_in(&code_checkout, plan).await?
                        && is_ancestor_in(&code_checkout, plan, &sync_tip).await?)
            } else {
                false
            };
            if !landed {
                ensure!(
                    matches!(options.conflict_action, SyncConflictAction::Resolve(_)),
                    "an isolated sync conflict ({}) is open at {}. Resolve the files and run `{}` or cancel with `{abort_keep_cmd}`",
                    state.conflict_id,
                    crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
                    state.resolve_command(false)
                );
                ensure!(
                    sync_tip == state.import_parent(),
                    "sync reference {sync_ref} moved from expected local_parent {} to {sync_tip} while resolving conflict {}. Preserve your files with `{abort_keep_cmd}` and rerun sync",
                    state.import_parent(),
                    state.conflict_id
                );
            }

            let (
                RecordedSyncBasis {
                    head_id,
                    commit,
                    pending,
                    ..
                },
                _,
            ) = self.read_recorded_legacy_basis(
                &code_checkout,
                &sync_tip,
                &profile,
                basis.memory_capable,
            )?;
            let recorded = commit.context("missing SQLite basis for conflict resolution")?;
            let expected_local_parent = state.import_parent().to_owned();
            let validated_incoming_parent = state.incoming_parent.clone();
            progress
                .opening
                .deferred
                .clone_from(&state.opening.deferred);
            let mut decisions = conflict_task_ids(&code_checkout, &state)?;
            if let Some(held) = &state.opening.held
                && recorded == expected_local_parent
            {
                let base = state
                    .comparison
                    .as_ref()
                    .and_then(|c| c.validation_base.as_deref())
                    .context("missing agreed versions for held tasks")?;
                let released = held.private.as_ref().map_or(&decisions, |p| &p.held_tasks);
                let read = |commit, ids: &BTreeSet<WorkId>| {
                    git::read_tasks_at(
                        &code_checkout,
                        &self.project_id,
                        commit,
                        ids.iter().copied(),
                        crate::operation_time::MINIMUM,
                    )
                };
                let mut agreed = read(base, released)?;
                let mut captured = read(held.captured.as_deref().unwrap_or(&held.local), released)?;
                // Authorize replacing only the original pending overlap.
                // The newly fetched tip is checked separately before CAS.
                let mut peer = if let Some(private) = &held.private {
                    let clean = released
                        .difference(&private.unmerged_held)
                        .copied()
                        .collect();
                    let mut docs = read(&held.incoming, &clean)?;
                    docs.extend(read(&state.local_parent, &private.unmerged_held)?);
                    let project = resolution_proof_project(&state.project_id, state.include_notes);
                    progress.resolution_peer = git::read_resolution_task_proof_at(
                        &code_checkout,
                        &project,
                        &state.incoming_parent,
                        &private.unmerged_held,
                        directory::MAX_TREE_BYTES,
                    )?;
                    // Every unmerged held task needs proof from the pinned
                    // peer. Record unusable proof for the writer as well.
                    for &task in &private.unmerged_held {
                        progress.resolution_peer.entry(task).or_insert(None);
                    }
                    docs
                } else {
                    read(&held.incoming, released)?
                };
                progress.resolving = released
                    .iter()
                    .map(|&task| TaskTextOverlap {
                        task,
                        incoming_commit: state.local_parent.clone(),
                        base: agreed.remove(&task).flatten(),
                        local: captured.remove(&task).flatten(),
                        incoming: peer.remove(&task).flatten(),
                    })
                    .collect();
            }
            let mut remote_decisions = decisions.clone();
            let mut automatic_peer = BTreeSet::new();
            if let Some(initial) = &state.initial_task_changes {
                // A choice matching a parent has no final delta on that
                // side. It is still an edit if the automatic merge was
                // different. Keep the two comparisons independent.
                // Graph validation displays even one-sided changes for
                // context. Those rows carry no explicit choice unless
                // edited. Keep real Git conflicts and released overlaps
                // fenced, including when both kinds share an editor.
                let validation_row = |id: &WorkId| match &state.opening.held {
                    None => {
                        state.refused_completion() != Some(*id)
                            && state
                                .comparison
                                .as_ref()
                                .is_some_and(|c| c.validation_base.is_some())
                    }
                    Some(held) => held.private.as_ref().is_some_and(|private| {
                        private.validation_base.is_some() && !private.held_tasks.contains(id)
                    }),
                };
                automatic_peer.extend(pending.iter().copied().filter(|id| {
                    !initial.from_incoming.contains(id)
                        && if decisions.contains(id) {
                            validation_row(id)
                        } else {
                            initial.from_local.contains(id)
                        }
                }));
                decisions.extend(&initial.from_local);
                // For graph context, the initial index catches a choice
                // back to incoming. check_resolution_tip also compares
                // the final candidate with incoming, so a row is free to
                // advance only when both versions matched the peer.
                remote_decisions.retain(|id| !validation_row(id));
                remote_decisions.extend(&initial.from_incoming);
            }
            // An untouched automatic peer version of a pending task can
            // retract a hold. Let the writer check its three versions just
            // as on ordinary import. A file edited since opening (even
            // back to the private parent) still needs the decision fence.
            let local_decisions = |candidate: &str| -> Result<BTreeSet<WorkId>> {
                let mut checked = decisions.clone();
                if !automatic_peer.is_empty() {
                    let edited =
                        changed_task_paths(&code_checkout, &validated_incoming_parent, candidate)?;
                    for task in &automatic_peer {
                        if !edited.contains(&format!(".engram/tasks/{}.json", task.0)) {
                            checked.remove(task);
                        }
                    }
                }
                Ok(checked)
            };

            let with_cancellation = |error: anyhow::Error| {
                if matches!(
                    error.downcast_ref::<crate::storage::StoreError>(),
                    Some(crate::storage::StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::DivergentPlanning,
                        ..
                    })
                ) {
                    error.context(format!("Keep your edits with `{abort_keep_cmd}` and rerun sync to compare new inputs"))
                } else {
                    error
                }
            };
            // The callbacks coexist. Validation records fetched tips on
            // the guard while the importer records application on progress.
            let mut guard = progress.guard.take();
            let remote_for_resolve = Route::new(options.remote, guard.as_mut());
            let branch_for_resolve = options.branch;
            let mut resolution_preview = None;
            let preview_slot = &mut resolution_preview;
            let fetched_slot = &mut first_fetch;
            let admission_slot = &mut admitted;
            let validate_remote = |candidate: String, include_memories: bool| {
                let code_checkout = code_checkout.clone();
                let common_git_dir = common_git_dir.clone();
                let validated_incoming_parent = validated_incoming_parent.clone();
                let local_parent = expected_local_parent.as_str();
                let abort_keep_cmd = &abort_keep_cmd;
                let pending = &pending;
                let mut decisions = remote_decisions;

                async move {
                    let (fetched, prefetched_admitted) = if include_memories {
                        self.fetch_and_check_memory_revisions(
                            &code_checkout,
                            &common_git_dir,
                            remote_for_resolve,
                            branch_for_resolve,
                            &candidate,
                            Some(validated_incoming_parent.as_str()),
                            true,
                        )
                        .await
                        .context(ResolutionIssue::Remote)?
                    } else {
                        (
                            fetch(
                                &code_checkout,
                                &common_git_dir,
                                remote_for_resolve,
                                branch_for_resolve,
                                &candidate,
                            )
                            .await
                            .context(ResolutionIssue::Remote)?,
                            None,
                        )
                    };
                    // A pending deletion can also be restored by a new
                    // remote commit while a resolution is open.
                    if fetched.as_deref() != Some(validated_incoming_parent.as_str()) {
                        decisions.extend(git::absent_task_ids(
                            &code_checkout,
                            &self.project_id,
                            &candidate,
                            pending,
                        )?);
                    }
                    *preview_slot = check_resolution_tip(
                        &code_checkout,
                        &common_git_dir,
                        branch_for_resolve,
                        &decisions,
                        (local_parent, &validated_incoming_parent),
                        fetched.as_deref(),
                        &candidate,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "stale conflict resolution. Keep your edits with `{abort_keep_cmd}`, rerun the original sync and compare the new inputs"
                        )
                    }).context(ResolutionIssue::Stale)?;
                    *fetched_slot = PrefetchedRemote::Fetched(fetched);
                    *admission_slot = prefetched_admitted;
                    Ok(())
                }
            };

            if landed {
                // The durable phase can precede either outcome of SQLite
                // COMMIT. Replay the pinned plan only after checking the
                // actual import basis, without reading mutable edited files.
                let planned = state
                    .planned_merge_oid
                    .as_deref()
                    .context("missing conflict plan")?;
                let unapplied = recorded != planned
                    && !is_ancestor_in(&code_checkout, planned, &recorded).await?;
                let import_memories = basis.memory_capable;
                if unapplied {
                    ensure!(
                        recorded == expected_local_parent && planned == sync_tip,
                        "the interrupted resolution no longer matches its SQLite basis or pinned sync ref. Preserve the files and inspect {sync_ref}. If you exported manually, cancel with `{abort_keep_cmd}` before retrying"
                    );
                    let legacy = ResolutionCheckout::observe(&code_checkout, &state)
                        .await
                        .context(ResolutionIssue::Publication)?;
                    let pin = super::task_sync_conflict::conflict_planned_pin_ref(
                        &self.project_id,
                        options.branch,
                        &state.conflict_id,
                    );
                    validate_remote(sync_tip.clone(), import_memories).await?;
                    let title_exclusions = Box::pin(resolution_title_exclusions(
                        &code_checkout,
                        &common_git_dir,
                        &state,
                        &sync_tip,
                    ))
                    .await?;
                    let (receipt, memory_bytes) =
                        self.import_and_publish_conflict_resolution_from_ref(
                            &code_checkout,
                            &sync_ref,
                            &sync_tip,
                            &sync_tip,
                            import_memories,
                            Some(&mut cached_memories),
                            progress,
                            comparisons.as_deref_mut(),
                            Some(&local_decisions(&sync_tip)?),
                            &title_exclusions,
                            &head_id,
                            |outcome| {
                                let rejected: Vec<&TaskSyncTaskResult> = outcome
                                    .result
                                    .tasks
                                    .iter()
                                    .filter(|task| task.status != TaskSyncTaskStatus::Applied)
                                    .collect();
                                if outcome.memory_partial || !rejected.is_empty() {
                                    let reason =
                                        first_outcome_unapplied_reason(&outcome.memories, rejected);
                                    return Err(anyhow::anyhow!(
                                        "published conflict commit {sync_tip} could not finish importing into SQLite: {reason}"
                                    ).context(ResolutionIssue::Held));
                                }
                                // Admission ran again after rollback. The new
                                // transaction owns its own head and outcomes.
                                state.planned_import = Some(ImportSummary::from_outcome(outcome));
                                super::task_sync_conflict::save_conflict_state_atomic(&common_git_dir, &state)?;
                                atomic_sync_ref_tx_sync(&code_checkout, &[
                                    legacy.verify(),
                                    RefTxOp::Verify { reference: &sync_ref, oid: &sync_tip },
                                    RefTxOp::Verify { reference: &pin, oid: &sync_tip },
                                ]).with_context(|| format!(
                                    "the legacy data branch, private ref or plan changed during recovery. Preserve your files with `{abort_keep_cmd}` and reconcile the changed inputs"
                                )).context(ResolutionIssue::Publication)
                            },
                            Utc::now(),
                        ).map_err(with_cancellation)?;
                    if import_memories && !receipt.memory_partial {
                        let oid = committed_memories_tree_oid_in(&code_checkout, &sync_tip)?;
                        verified_memory_tree = Some((oid, memory_bytes));
                    }
                    conflict_already_imported = true;
                } else {
                    // The plan committed. A later CAS can still be ahead
                    // of SQLite. Replay that gap with ordinary hold rules.
                    ensure!(
                        head_id == enrolled.head_id
                            && enrolled.commit.as_deref() == Some(&recorded),
                        "SQLite basis moved during recovery. Retry sync"
                    );
                }
            } else {
                ensure!(
                    recorded == expected_local_parent,
                    "SQLite basis changed while resolving the conflict. Preserve your edits with `{abort_keep_cmd}` and rerun sync"
                );
                state.publication_head = Some(head_id.clone());
                let resolve_comparisons = comparisons.as_deref_mut();
                sync_tip =
                    Box::pin(publish_conflict_resolution(
                        &code_checkout,
                        &common_git_dir,
                        &mut state,
                        |local_parent, incoming_parent, candidate| {
                            self.require_sync_merge_memory_publication(
                                &code_checkout,
                                local_parent,
                                incoming_parent,
                                candidate,
                            )
                        },
                        validate_remote,
                        |candidate, include_memories, title_exclusions, publish_on_admitted| {
                            let (receipt, memory_bytes) =
                                self.import_and_publish_conflict_resolution_from_ref(
                                    &code_checkout,
                                    &sync_ref,
                                    &expected_local_parent,
                                    candidate,
                                    include_memories,
                                    Some(&mut cached_memories),
                                    progress,
                                    resolve_comparisons,
                                    Some(&local_decisions(candidate)?),
                                    title_exclusions,
                                    &head_id,
                                    |outcome| {
                                        let rejected: Vec<&TaskSyncTaskResult> = outcome
                                            .result
                                            .tasks
                                            .iter()
                                            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
                                            .collect();
                                        if outcome.memory_partial || !rejected.is_empty() {
                                            let reason = first_outcome_unapplied_reason(
                                                &outcome.memories,
                                                rejected.iter().copied(),
                                            );
                                            let active_run = rejected.iter().any(|task| {
                                                task.status == TaskSyncTaskStatus::Held
                                                    && task.reason.as_deref() == Some("active_run")
                                            });
                                            let (issue, claim_remedy) = if active_run {
                                                (ResolutionIssue::Held, "release the blocking claim and retry after addressing any other blockers, or ")
                                            } else {
                                                (ResolutionIssue::ImportRefused, "")
                                            };
                                            let message = format!(
                                                "merge candidate commit {candidate} failed pre-CAS importer admission: {reason}; when project rules permit, {claim_remedy}cancel with `{abort_keep_cmd}` and rerun sync so unpublished local edits export before re-merging"
                                            );
                                            return Err(completion_admission_error(
                                                CompletionImportStage::Resolution,
                                                &rejected,
                                                &outcome.result.tasks,
                                                message,
                                            ).context(issue));
                                        }
                                        publish_on_admitted(ImportSummary::from_outcome(outcome)).context(ResolutionIssue::Publication)
                                    },
                                    Utc::now(),
                                ).map_err(with_cancellation)?;
                            if include_memories && !receipt.memory_partial {
                                let oid =
                                    committed_memories_tree_oid_in(&code_checkout, candidate)?;
                                verified_memory_tree = Some((oid, memory_bytes));
                            }
                            Ok(())
                        },
                    ))
                    .await?;
                conflict_already_imported = true;
            }
            progress.guard = guard;
            progress.preview = resolution_preview;
            // Retain the published conflict state (including its bound
            // `remote` and `no_push` policy) until this invocation finishes
            // its follow-up fetch/import/export/push cleanly, so an offline
            // `ls-remote`/`fetch` failure after a `--no-push` resolution
            // never drops the `--no-push` guard before the next sync.
            pending_conflict_cleanup = Some(state);
        }

        if sync_tip != sync_tip_before_conflict {
            check_commit_in(&code_checkout, &sync_tip)?;
            basis = directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                .context("initialize and import the committed data folder before syncing")?;
        }

        // Any ref CAS can precede a rolled-back SQLite transaction,
        // including an unpushed merge after a committed resolution.
        // Reconcile a destructive gap with the current remote first:
        // its restoring commit may descend from just the incoming parent.
        // A refused removal can stay pending at an already recorded
        // commit. The importer retries it even when there is no Git diff.
        let replay_gap = !conflict_already_imported
            && enrolled
                .commit
                .as_deref()
                .is_some_and(|base| base != sync_tip);
        let provisional = if !conflict_already_imported && !replay_gap {
            enrolled.pending_additions(&code_checkout, &self.project_id, &sync_tip)?
        } else {
            BTreeSet::new()
        };
        let replay_removals = !conflict_already_imported
            && (!provisional.is_empty()
                || !enrolled
                    .removal_paths(&code_checkout, &self.project_id, &sync_tip)?
                    .is_empty());

        if matches!(first_fetch, PrefetchedRemote::Unfetched) && basis.memory_capable {
            let (fetched, prefetched_admitted) = self
                .fetch_and_check_memory_revisions(
                    &code_checkout,
                    &common_git_dir,
                    Route::new(options.remote, progress.guard.as_mut()),
                    options.branch,
                    &sync_tip,
                    None,
                    replay_gap || replay_removals,
                )
                .await?;
            first_fetch = PrefetchedRemote::Fetched(fetched);
            admitted = prefetched_admitted;
        } else if matches!(first_fetch, PrefetchedRemote::Unfetched) && replay_removals {
            first_fetch = PrefetchedRemote::Fetched(
                fetch(
                    &code_checkout,
                    &common_git_dir,
                    Route::new(options.remote, progress.guard.as_mut()),
                    options.branch,
                    &sync_tip,
                )
                .await?,
            );
        }

        if !provisional.is_empty() {
            let PrefetchedRemote::Fetched(Some(incoming)) = &first_fetch else {
                bail!(
                    "pending task restoration needs the incoming branch. Restore it and retry sync"
                );
            };
            ensure!(
                !is_ancestor_in(&code_checkout, incoming, &sync_tip).await?,
                "the incoming branch no longer contains the pending restoration. Restore the branch and retry sync"
            );
        }

        let mut replayed_holds = None;
        if replay_removals
            && let PrefetchedRemote::Fetched(Some(incoming)) = &first_fetch
            && incoming != &sync_tip
        {
            let mut released = Vec::new();
            let pending = if !replay_gap
                && pending_conflict_cleanup.is_none()
                && !is_ancestor_in(&code_checkout, incoming, &sync_tip).await?
            {
                self.prepare_pending_merge(
                    &code_checkout,
                    &common_git_dir,
                    options.branch,
                    &sync_ref,
                    &mut sync_tip,
                    incoming,
                    &profile,
                    &basis,
                    &enrolled.head_id,
                    &mut released,
                    comparisons.as_deref_mut(),
                    progress,
                    &mut verified_memory_tree,
                )
                .await?
            } else {
                None
            };
            let additions;
            let merge_basis = match &pending {
                Some(id) => {
                    additions = if enrolled.commit.as_deref() == Some(&sync_tip) {
                        provisional
                    } else {
                        enrolled.pending_additions(&code_checkout, &self.project_id, &sync_tip)?
                    };
                    MergeBasis::Pending(id, &additions, &released)
                }
                None => MergeBasis::Replay(&enrolled.head_id),
            };
            if let Some((_, held)) = Box::pin(self.merge_sync_ref(
                &code_checkout,
                &common_git_dir,
                options,
                &sync_ref,
                &mut sync_tip,
                incoming,
                &basis,
                basis.memory_capable,
                merge_basis,
                progress,
                comparisons.as_deref_mut(),
                &mut verified_memory_tree,
            ))
            .await
            .inspect_err(|_| progress.comparison_failed(&sync_tip, incoming))?
            {
                replayed_holds = Some(held);
                basis = directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                    .context("missing replay target envelope")?;
            }
        }

        let mut sync_memories = basis.memory_capable;
        let mut held_tasks = if let Some(held) = replayed_holds {
            held
        } else if conflict_already_imported
            && (progress.guard.is_none() || progress.application.is_some())
        {
            Vec::new()
        } else {
            progress.released = None;
            let result = self.import_sync_commit_with_basis(
                &code_checkout,
                &sync_ref,
                &sync_tip,
                sync_memories,
                (!conflict_already_imported).then_some((&basis, &enrolled.head_id)),
                Some(&mut cached_memories),
                progress,
                None,
                None,
                comparisons.as_deref_mut(),
                Some(&mut verified_memory_tree),
            );
            // Even after a ref-before-SQLite interruption, this import
            // has now committed the exact private tip. Reconcile only
            // the released overlaps reported from that confirmed head.
            if let Err(ref refusal) = result
                && let Some(mut released) = progress.released.take()
            {
                let context = || format!("{refusal:#}. Could not reconcile released planning");
                if matches!(first_fetch, PrefetchedRemote::Unfetched) {
                    first_fetch = PrefetchedRemote::Fetched(
                        fetch(
                            &code_checkout,
                            &common_git_dir,
                            Route::new(options.remote, progress.guard.as_mut()),
                            options.branch,
                            &sync_tip,
                        )
                        .await
                        .with_context(context)?,
                    );
                }
                let PrefetchedRemote::Fetched(Some(incoming)) = &first_fetch else {
                    bail!("{}. The remote data branch was removed", context());
                };
                // The peer may retract the hold while competing with a
                // different task in SQLite. Export that work before either
                // opening the held comparison or importing the advance.
                // A pending neighbour can also require an independent
                // export even when the peer has not advanced at all.
                if released.retry_unpublished
                    || (released
                        .needs_export(&code_checkout, &sync_tip, incoming)
                        .with_context(context)?
                        && !is_ancestor_in(&code_checkout, incoming, &sync_tip)
                            .await
                            .with_context(context)?)
                {
                    released.head = self
                        .prepare_pending_merge(
                            &code_checkout,
                            &common_git_dir,
                            options.branch,
                            &sync_ref,
                            &mut sync_tip,
                            incoming,
                            &profile,
                            &basis,
                            &released.head,
                            &mut released.overlaps,
                            comparisons.as_deref_mut(),
                            progress,
                            &mut verified_memory_tree,
                        )
                        .await
                        .with_context(context)?
                        .context("missing confirmed basis for released planning")?;
                }
                let (memories, held) = Box::pin(self.merge_sync_ref(
                    &code_checkout,
                    &common_git_dir,
                    options,
                    &sync_ref,
                    &mut sync_tip,
                    incoming,
                    &basis,
                    sync_memories,
                    MergeBasis::Pending(&released.head, &BTreeSet::new(), &released.overlaps),
                    progress,
                    comparisons.as_deref_mut(),
                    &mut verified_memory_tree,
                ))
                .await
                .inspect_err(|_| progress.comparison_failed(&sync_tip, incoming))
                .with_context(context)?
                .context("missing peer advance for released planning")?;
                basis = directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                    .context("missing merged data envelope")?;
                sync_memories = memories;
                held
            } else {
                result?
            }
        };
        let known_memories = cached_memories
            .as_ref()
            .filter(|(oid, _)| oid == &sync_tip)
            .map(|(_, map)| map);
        // A held peer edit can have been withdrawn since our local tip.
        // Keep the conflict intact until the fetched candidate has gone
        // through normal admission. Never export or push against it first.
        let compare_fetched = held_tasks.iter().any(changed_held_planning);
        let (mut withheld_memories, mut withheld_tasks) = if compare_fetched {
            (Vec::new(), Vec::new())
        } else {
            self.export_sync_ref(
                &code_checkout,
                &common_git_dir,
                options.branch,
                &sync_ref,
                &mut sync_tip,
                &profile,
                sync_memories,
                Some(&basis),
                known_memories,
                progress,
                ExportImport::RetryHolds(&mut held_tasks),
                comparisons.as_deref_mut(),
                &mut verified_memory_tree,
            )
            .await?
        };

        let mut last_strict_retry = None;
        for _ in 0..2 {
            let incoming = match std::mem::replace(&mut first_fetch, PrefetchedRemote::Unfetched) {
                PrefetchedRemote::Fetched(incoming) => incoming,
                PrefetchedRemote::Unfetched => {
                    let incoming = fetch(
                        &code_checkout,
                        &common_git_dir,
                        Route::new(options.remote, progress.guard.as_mut()),
                        options.branch,
                        &sync_tip,
                    )
                    .await?;
                    if sync_memories
                        && let Some(remote_tip) = incoming.as_deref()
                        && sync_tip != remote_tip
                    {
                        git::require_immutable_memory_revisions(
                            &code_checkout,
                            &self.project_id,
                            remote_tip,
                            &sync_tip,
                        )
                        .with_context(|| MemoryComparison::new(&sync_tip, remote_tip))?;
                    }
                    incoming
                }
            };
            let merged_outcome = match incoming.as_deref() {
                Some(incoming) => Box::pin(self.merge_sync_ref(
                    &code_checkout,
                    &common_git_dir,
                    options,
                    &sync_ref,
                    &mut sync_tip,
                    incoming,
                    &basis,
                    sync_memories,
                    MergeBasis::Ordinary {
                        held: &held_tasks,
                        recovering_conflict: pending_conflict_cleanup.is_some(),
                    },
                    progress,
                    comparisons.as_deref_mut(),
                    &mut verified_memory_tree,
                ))
                .await
                .inspect_err(|_| progress.comparison_failed(&sync_tip, incoming))?,
                None => None,
            };
            if let (Some((merged_memories, imported_held)), Some(incoming)) =
                (merged_outcome.as_ref(), incoming.as_ref())
            {
                sync_memories = *merged_memories;
                if incoming != &sync_tip {
                    self.require_sync_memory_publication(&code_checkout, incoming, &sync_tip)
                        .with_context(|| MemoryComparison::new(&sync_tip, incoming))?;
                    admitted = Some((incoming.clone(), sync_tip.clone()));
                }
                held_tasks = imported_held.clone();
            } else if incoming.is_some()
                && let Some(merge) = &progress.deferred_merge
            {
                // A rejected push can leave the peer tip unchanged. The holder
                // may still have edited or released a pending task since admission.
                let confirming = merge.held.clone();
                if let Some(report) = progress.applied.deferred.last_mut() {
                    report.pending_candidate = Some(sync_tip.clone());
                }
                held_tasks = self.import_sync_commit(
                    &code_checkout,
                    &sync_ref,
                    &sync_tip,
                    sync_memories,
                    progress,
                    Some(&confirming),
                    None,
                    comparisons.as_deref_mut(),
                    Some(&mut verified_memory_tree),
                )?;
            }
            if held_tasks.iter().any(changed_held_planning) {
                return refuse_unapplied(&[], false, &held_tasks);
            }
            if merged_outcome.is_some() || (options.include_memories && !sync_memories) {
                sync_memories |= options.include_memories;
                (withheld_memories, withheld_tasks) = self
                    .export_sync_ref(
                        &code_checkout,
                        &common_git_dir,
                        options.branch,
                        &sync_ref,
                        &mut sync_tip,
                        &profile,
                        sync_memories,
                        None,
                        None,
                        progress,
                        ExportImport::RetryHolds(&mut held_tasks),
                        comparisons.as_deref_mut(),
                        &mut verified_memory_tree,
                    )
                    .await?;
            }
            let same = incoming.as_deref() == Some(sync_tip.as_str());
            if let Some(remote_tip) = incoming.as_deref().filter(|tip| *tip != sync_tip)
                && admitted.as_ref().is_none_or(|(remote, candidate)| {
                    remote != remote_tip || candidate != &sync_tip
                })
            {
                self.require_sync_memory_publication(&code_checkout, remote_tip, &sync_tip)
                    .with_context(|| MemoryComparison::new(&sync_tip, remote_tip))?;
            }
            let published = if let Some(guard) = progress.guard.as_mut() {
                let partial =
                    has_unapplied_changes(&held_tasks, &withheld_tasks, &withheld_memories);
                match Box::pin(
                    guard.decide(
                        self,
                        &code_checkout,
                        &common_git_dir,
                        options,
                        &sync_tip,
                        incoming.as_deref(),
                        &profile,
                        sync_memories,
                        partial,
                        progress.application.as_ref(),
                        progress
                            .status
                            .as_mut()
                            .context("missing strict sync status")?,
                    ),
                )
                .await?
                {
                    publication::Decision::Retry(cause) => {
                        last_strict_retry = Some(cause);
                        continue;
                    }
                    publication::Decision::Stop => false,
                    publication::Decision::Published => true,
                }
            } else if options.no_push || same {
                false
            } else {
                let mut report = progress.applied.deferred.last_mut();
                if let Some(report) = &mut report {
                    report.pending_candidate = Some(sync_tip.clone());
                }
                // Recheck the legacy branch before pushing so an unpublished legacy
                // commit created while a conflict was open or being resolved is
                // never silently bypassed by remote publication.
                if let Some(legacy_tip) = resolve_ref_oid(&code_checkout, &legacy_ref).await?
                    && legacy_tip != sync_tip
                    && !is_ancestor_in(&code_checkout, &legacy_tip, &sync_tip).await?
                {
                    if let Some(published_state) = pending_conflict_cleanup.as_ref() {
                        let clear_cmd = published_state.resolve_command(true);
                        bail!(
                            "legacy data branch {legacy_ref} ({legacy_tip}) contains commits not included in {sync_ref} ({sync_tip}); run `{clear_cmd}` to close the published conflict record first, then reconcile or rerun sync before pushing"
                        );
                    }
                    bail!(
                        "legacy data branch {legacy_ref} ({legacy_tip}) contains commits not included in {sync_ref} ({sync_tip}); preserve or reconcile those legacy commits before pushing"
                    );
                }
                if let Some(deferred) = &mut progress.deferred_merge {
                    deferred.recheck(
                        &code_checkout,
                        &self.project_id,
                        incoming.as_deref(),
                        &sync_tip,
                    )?;
                }
                check_ref_at(&code_checkout, &sync_ref, &sync_tip)?;
                if !push(
                    &code_checkout,
                    options.remote,
                    options.branch,
                    &sync_tip,
                    report,
                )
                .await?
                {
                    #[cfg(test)]
                    if let Some(hook) = super::task_sync_conflict::AFTER_PUSH_REJECTION.take() {
                        hook()?;
                    }
                    continue;
                }
                true
            };
            if let Some(published_state) = pending_conflict_cleanup.take() {
                conflict_notice = finish_published_conflict_cleanup(
                    &code_checkout,
                    &common_git_dir,
                    &published_state,
                )
                .await?;
            }
            if let Some(journal) = &progress.journal {
                journal.clear()?;
            }
            return Ok(FolderSyncReceipt {
                local_head: sync_tip.clone(),
                remote_head: if published
                    || progress
                        .status
                        .as_ref()
                        .is_some_and(|s| s.publication == SyncPublication::AlreadyEqual)
                {
                    Some(sync_tip)
                } else {
                    incoming
                },
                pushed: published,
                publication_status: progress.status.take(),
                prior_imports,
                held_tasks,
                withheld_memories,
                withheld_tasks,
                conflict_notice,
                retry_notice: progress.applied.retry_notice(),
            });
        }
        if let Some(cause) = last_strict_retry {
            let transport = Route::new(options.remote, progress.guard.as_mut()).transport();
            bail!(
                "strict sync over {transport} reached the retry limit. On the final attempt, {cause}. The local commit is preserved. Check the remote branch and rerun your original sync invocation"
            );
        }
        bail!(
            "the data branch changed or rejected publication twice. The local commit is preserved on {sync_ref}. Check the remote branch and rerun your original sync invocation"
        )
    }

    // A landed export proves only its own postimages. Confirm those under
    // the writer and leave pending tasks for the normal sync import, which
    // checks the fetched tip before retrying any irreversible removals.
    fn confirm_export_without_retrying_pending(
        &self,
        repo: &Path,
        sync_ref: &str,
        proof: &FolderExportConfirmation,
        include_memories: bool,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let basis = directory::committed_folder_basis_in(repo, &proof.commit)?
            .context("the recovered export is missing .engram/project.json")?;
        ensure!(
            basis.project_id == self.project_id
                && proof.head.project_id == self.project_id
                && basis.profile.include_notes == proof.head.profile.include_notes,
            "the recovered export does not match the project's recorded profile"
        );
        ensure!(
            !basis.memory_capable || include_memories,
            "the recovered export requires its memory profile"
        );
        self.lock_store_at(now)?
            .confirm_task_sync_folder_export(proof, false, include_memories, now, || {
                data_worktree::check_ref_contains_commit(repo, sync_ref, &proof.commit)
            })
            .map(|_| ())
    }

    async fn recover_pending_export_intent(
        &self,
        code_checkout: &Path,
        common_git_dir: &Path,
        branch: &str,
        sync_ref: &str,
        sync_tip: &str,
    ) -> Result<bool> {
        let Some(intent) = load_export_intent(common_git_dir, &self.project_id, branch)? else {
            return Ok(false);
        };
        let owner = self.folder_write_owner()?;
        let intent_path = export_intent_path(common_git_dir, &self.project_id, branch)?;
        let planned_exists = commit_exists_in(code_checkout, &intent.planned_commit_oid).await?;
        let landed = planned_exists
            && (sync_tip == intent.planned_commit_oid
                || is_ancestor_in(code_checkout, &intent.planned_commit_oid, sync_tip).await?);
        if owner != intent.owner {
            if landed {
                bail!(
                    "another local Engram store has an unfinished post-CAS export recovery for {sync_ref} ({}); finish syncing from that store first, or inspect and remove {} if that store was retired",
                    intent.planned_commit_oid,
                    crate::terminal_error_command(&intent_path.display().to_string())
                );
            }
            // Leave a foreign store's unsettled intent and pin intact for its owner.
            return Ok(false);
        }
        if !landed {
            remove_export_intent(common_git_dir, &self.project_id, branch)?;
            let _ = unpin_export_planned_commit(code_checkout, &self.project_id, branch).await;
            return Ok(true);
        }
        let now = Utc::now();
        let lookup = ExportProfile {
            include_notes: intent.next_head.profile.include_notes,
            origin_machine: None,
        };
        let recorded = self.task_sync_folder_head(&lookup, now)?;
        let recorded_commit = match recorded.as_ref() {
            Some((_, head)) => self
                .folder_import_source(head, now)?
                .map(|basis| basis.commit),
            None => None,
        };
        let already_confirmed = match recorded_commit.as_deref() {
            Some(commit) if commit == intent.planned_commit_oid => true,
            Some(commit) => {
                if !commit_exists_in(code_checkout, commit).await? {
                    bail!(
                        "SQLite's recorded sync basis commit {commit} is missing from Git while recovering pending export intent {} for commit {} on {sync_ref}; if SQLite was restored from backup or diverged externally, inspect SQLite against {sync_ref} and remove the stale intent file before retrying",
                        crate::terminal_error_command(&intent_path.display().to_string()),
                        intent.planned_commit_oid
                    );
                }
                is_ancestor_in(code_checkout, &intent.planned_commit_oid, commit).await?
            }
            None => false,
        };
        if !already_confirmed {
            // Reconstruct exact exported task changes directly from the pinned
            // Git commit so the write-ahead export intent stays compact even
            // for large exports.
            let loaded_tasks = git::read_tasks_with_sizes_at(
                code_checkout,
                &self.project_id,
                &intent.planned_commit_oid,
                intent.changed_ids.iter().copied(),
                crate::operation_time::MINIMUM,
            )?;
            let changes = intent
                .changed_ids
                .iter()
                .map(|id| {
                    let doc = loaded_tasks
                        .get(id)
                        .and_then(|opt| opt.as_ref().map(|(doc, _)| doc.clone()));
                    (*id, doc)
                })
                .collect();
            // If an earlier attempt already appended the provisional
            // `FolderDisk::Written` export head to SQLite before failing/exiting
            // prior to the confirming import, reuse that exact recorded head ID
            // instead of re-appending (which would fail with BaselineHeadMoved).
            // If a concurrent manual export wrote a provisional `FolderDisk::Written`
            // head from the same parent source after our crash, re-anchor
            // `next_head.previous` to that recorded head so recovery completes
            // instead of wedging on `BaselineHeadMoved`.
            let confirmation = match recorded {
                Some((existing_id, existing_head)) if existing_head == intent.next_head => {
                    crate::task_sync::data_worktree::check_ref_contains_commit(
                        code_checkout,
                        sync_ref,
                        &intent.planned_commit_oid,
                    )?;
                    FolderExportConfirmation {
                        expected: existing_id,
                        head: existing_head.clone(),
                        commit: intent.planned_commit_oid.clone(),
                        task_bytes: intent.task_bytes,
                        changes,
                        explicit_rebuild: existing_head.reason
                            == crate::storage::FolderHeadReason::Rebuild,
                    }
                }
                Some((existing_id, existing_head))
                    if matches!(existing_head.disk, crate::storage::FolderDisk::Written { .. })
                        && !existing_head.rewritten
                        && recorded_commit.as_deref() == Some(intent.parent_oid.as_str()) =>
                {
                    let mut anchored_head = intent.next_head;
                    anchored_head.previous = Some(existing_id);
                    self.confirm_sync_ref_export_parts(
                        code_checkout,
                        sync_ref,
                        &intent.planned_commit_oid,
                        anchored_head,
                        intent.task_bytes,
                        changes,
                        intent.include_memories,
                        now,
                    )
                    .with_context(|| {
                        format!(
                            "failed to recover pending export intent {} for commit {} on {sync_ref}; if SQLite was restored from backup or diverged externally, inspect SQLite against {sync_ref} and remove the stale intent file before retrying",
                            crate::terminal_error_command(&intent_path.display().to_string()),
                            intent.planned_commit_oid
                        )
                    })?
                }
                _ => self
                    .confirm_sync_ref_export_parts(
                        code_checkout,
                        sync_ref,
                        &intent.planned_commit_oid,
                        intent.next_head,
                        intent.task_bytes,
                        changes,
                        intent.include_memories,
                        now,
                    )
                    .with_context(|| {
                        format!(
                            "failed to recover pending export intent {} for commit {} on {sync_ref}; if SQLite was restored from backup or diverged externally, inspect SQLite against {sync_ref} and remove the stale intent file before retrying",
                            crate::terminal_error_command(&intent_path.display().to_string()),
                            intent.planned_commit_oid
                        )
                    })?,
            };
            self.confirm_export_without_retrying_pending(
                code_checkout,
                sync_ref,
                &confirmation,
                intent.include_memories,
                now,
            )?;
        }
        remove_export_intent(common_git_dir, &self.project_id, branch)?;
        let _ = unpin_export_planned_commit(code_checkout, &self.project_id, branch).await;
        Ok(true)
    }

    fn validate_sync_enrollment_and_profile(
        &self,
        code_checkout: &Path,
        commit_oid: &str,
        origin_machine: Option<&str>,
    ) -> Result<SyncEnrollment> {
        check_commit_in(code_checkout, commit_oid)?;
        let basis = directory::committed_folder_basis_in(code_checkout, commit_oid)?
            .context("initialize and import the committed data folder before syncing")?;
        let (head_id, head) = self
            .task_sync_folder_head(&basis.profile, Utc::now())?
            .filter(|(_, head)| {
                head.source.is_some() || !matches!(head.disk, crate::storage::FolderDisk::Unbound)
            })
            .context("import the committed data folder to enroll this host before syncing")?;
        let recorded_commit = self
            .folder_import_source(&head, Utc::now())?
            .map(|source| source.commit);
        let mut profile = head.profile;
        if let Some(alias) = origin_machine {
            ensure!(
                profile
                    .origin_machine
                    .as_deref()
                    .is_none_or(|recorded| recorded == alias),
                "use this host's recorded export alias for sync"
            );
            profile.origin_machine = Some(alias.to_owned());
        }
        ensure!(
            !profile.include_notes || profile.origin_machine.is_some(),
            "supply this host's export alias with --origin-machine to sync a notes-enabled folder"
        );
        profile.validate()?;
        Ok(SyncEnrollment {
            basis,
            profile,
            recorded: RecordedSyncBasis {
                head_id,
                commit: recorded_commit,
                last_import: head.source.map(|source| source.commit),
                pending: head.pending.into_keys().collect(),
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_and_check_memory_revisions(
        &self,
        code_checkout: &Path,
        common_git_dir: &Path,
        remote: Route<'_>,
        branch: &str,
        candidate_tip: &str,
        already_validated_parent: Option<&str>,
        check_divergent_retirements: bool,
    ) -> Result<(Option<String>, Option<(String, String)>)> {
        let incoming = fetch(code_checkout, common_git_dir, remote, branch, candidate_tip).await?;
        let mut admitted = None;
        if let Some(incoming) = &incoming
            && incoming != candidate_tip
        {
            if already_validated_parent == Some(incoming.as_str()) {
                admitted = Some((incoming.clone(), candidate_tip.to_owned()));
                return Ok((Some(incoming.clone()), admitted));
            }
            let base = merge_base(code_checkout, candidate_tip, incoming).await?;
            self.check_fetched_memory_revisions(
                code_checkout,
                candidate_tip,
                incoming,
                &base,
                check_divergent_retirements,
            )
            .with_context(|| MemoryComparison::new(candidate_tip, incoming))?;
            if base == *incoming {
                admitted = Some((incoming.clone(), candidate_tip.to_owned()));
            }
        }
        Ok((incoming, admitted))
    }

    fn check_fetched_memory_revisions(
        &self,
        repo: &Path,
        local: &str,
        incoming: &str,
        base: &str,
        check_divergent_retirements: bool,
    ) -> Result<()> {
        if base == incoming {
            return self.require_sync_memory_publication(repo, incoming, local);
        }
        if base == local || !check_divergent_retirements {
            // Fast-forward admission checks peer additions and retirements.
            git::require_immutable_memory_revisions(repo, &self.project_id, incoming, local)?;
        } else {
            let retired =
                git::divergent_memory_retirements(repo, &self.project_id, incoming, local)?;
            if !retired.is_empty() {
                self.read_store_at(Utc::now())?
                    .require_known_memory_retirements(&self.project_id, &retired)?;
            }
        }
        if base != local {
            git::require_immutable_memory_revisions(repo, &self.project_id, base, local)?;
        }
        Ok(())
    }

    // A clean attached checkout can be an intermediate remote commit.
    // Importing a deletion from it first would permanently retire an ID
    // which is present again at the fetched tip. The import target must
    // contain the checkout, even when a merge restores a pending task.
    #[allow(clippy::too_many_arguments)]
    async fn legacy_import_target(
        &self,
        repo: &Path,
        common_git_dir: &Path,
        options: &FolderSyncOptions<'_>,
        recorded: &RecordedSyncBasis,
        checkout: &str,
        include_notes: bool,
        include_memories: bool,
        confirming_write: bool,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<(String, bool)> {
        const CONFIRM_EXPORT: &str = "Preserve the pending export. From the exporting store, follow \
            'Preview and import an exact candidate' in docs/skills/engram-use/references/task-sync-manual.md \
            for the exact committed files. Import permanently retires removed IDs. Stop if any removal \
            is unapproved or a restored ID must be kept.";
        let (remote, branch) = (
            Route::new(options.remote, progress.guard.as_mut()),
            options.branch,
        );
        let removals = recorded.removal_paths(repo, &self.project_id, checkout)?;
        let fetched = if include_memories || !removals.is_empty() {
            let (tip, checked) = if include_memories {
                self.fetch_and_check_memory_revisions(
                    repo,
                    common_git_dir,
                    remote,
                    branch,
                    checkout,
                    None,
                    true,
                )
                .await?
            } else {
                (
                    fetch(repo, common_git_dir, remote, branch, checkout).await?,
                    None,
                )
            };
            *first_fetch = PrefetchedRemote::Fetched(tip.clone());
            *admitted = checked;
            tip
        } else {
            None
        };
        let peer = fetched.filter(|tip| !removals.is_empty() && tip != checkout);
        // A restoring descendant supersedes the attached checkout before
        // we need to decode the checkout's task bodies. Both transitions
        // still require their own profile and memory continuity checks.
        if let Some(tip) = peer.as_ref()
            && is_ancestor_in(repo, checkout, tip).await?
        {
            // A pending journal proves one specific commit only. Never
            // apply that proof to a successor or clear it on refusal.
            ensure!(
                !confirming_write,
                "the legacy checkout {checkout} removes tasks and the remote advanced to {tip}. {CONFIRM_EXPORT}"
            );
            let memories = admit_sync_candidate_commit(
                repo,
                &self.project_id,
                tip,
                include_notes,
                include_memories,
            )
            .inspect_err(|_| progress.comparison_failed(checkout, tip))?
            .memory_capable;
            if memories {
                self.require_sync_fast_forward_memory_publication(repo, checkout, tip)?;
            }
            return Ok((tip.clone(), memories));
        }
        // The checkout itself will be imported or used as an independent
        // merge operand. Validate it before constructing any preview.
        admit_sync_candidate_commit(
            repo,
            &self.project_id,
            checkout,
            include_notes,
            include_memories,
        )
        .inspect_err(|_| {
            progress.comparison_failed(recorded.commit.as_deref().unwrap_or(checkout), checkout)
        })?;
        if let Some(tip) = peer
            && !is_ancestor_in(repo, &tip, checkout).await?
        {
            // A competing modification, restoration or new dependent
            // must be considered before importing a local deletion.
            let editable = recorded
                .commit
                .as_deref()
                .filter(|_| !confirming_write)
                .map(|base| CheckoutPreview {
                    service: self,
                    options,
                    base,
                    head: &recorded.head_id,
                    opening: &progress.opening,
                });
            let (preview, proof) = Box::pin(preview_sync_merge(
                repo,
                common_git_dir,
                branch,
                checkout,
                &tip,
                PreviewPurpose::Checkout(editable.as_ref()),
            ))
            .await
            .inspect_err(|_| progress.comparison_failed(checkout, &tip))?;
            let changes = changed_task_paths(repo, checkout, &preview)?;
            if let Some(path) = removals.intersection(&changes).next() {
                ensure!(
                    !confirming_write,
                    "the merge of legacy checkout {checkout} with remote {tip} restores {}. {CONFIRM_EXPORT}",
                    super::terminal_error_line(path)
                );
                // Import both sides at once. Retrying the pending
                // deletion at checkout would retire the restored ID.
                if proof.memories {
                    self.require_sync_merge_memory_publication(repo, checkout, &tip, &preview)
                        .with_context(|| MemoryComparison::new(checkout, &tip))?;
                }
                return Ok((preview, proof.memories));
            }
            progress.preview = Some(proof);
        }
        Ok((checkout.to_owned(), include_memories))
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_or_migrate_sync_ref(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        legacy_checkout: &Path,
        options: &FolderSyncOptions<'_>,
        sync_ref: &str,
        legacy_ref: &str,
        existing_sync: Option<String>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<(String, bool)> {
        let branch = options.branch;
        let origin_machine = options.origin_machine;
        let (foreign_marker, recovered_legacy) = self
            .recover_settled_legacy_journal(
                marker,
                code_checkout,
                common_git_dir,
                legacy_checkout,
                branch,
                sync_ref,
                existing_sync.as_deref(),
            )
            .await?;

        let mut diverged = false;
        let result = if let Some(sync_tip) = &existing_sync {
            let existing_legacy = resolve_ref_oid(code_checkout, legacy_ref).await?;
            if let Some(legacy_tip) = existing_legacy
                && legacy_tip != *sync_tip
                && !is_ancestor_in(code_checkout, &legacy_tip, sync_tip).await?
            {
                if is_ancestor_in(code_checkout, sync_tip, &legacy_tip).await? {
                    Box::pin(self.adopt_legacy_descendant_commit(
                        marker,
                        code_checkout,
                        common_git_dir,
                        legacy_checkout,
                        options,
                        sync_ref,
                        legacy_ref,
                        sync_tip.clone(),
                        legacy_tip,
                        foreign_marker.as_ref(),
                        progress,
                        comparisons,
                        verified_memory_tree,
                        first_fetch,
                        admitted,
                    ))
                    .await
                } else {
                    // A previous local export can already have landed while
                    // the checkout still names the other, fetched parent.
                    diverged = true;
                    Err(anyhow::anyhow!(
                        "legacy data branch {legacy_ref} ({legacy_tip}) has commits not contained in {sync_ref} ({sync_tip}); reconcile the diverged legacy branch before syncing"
                    ))
                }
            } else {
                return Ok((sync_tip.clone(), recovered_legacy));
            }
        } else {
            Box::pin(self.migrate_legacy_branch_to_sync_ref(
                marker,
                code_checkout,
                common_git_dir,
                legacy_checkout,
                options,
                sync_ref,
                legacy_ref,
                foreign_marker.as_ref(),
                progress,
                comparisons,
                verified_memory_tree,
                first_fetch,
                admitted,
            ))
            .await
        };
        let error = match result {
            Ok(tip) => return Ok((tip, true)),
            Err(error) => error,
        };
        if foreign_marker.is_some()
            || !legacy_checkout.try_exists()?
            || !(diverged
                || error.is::<LegacyPlanningConflict>()
                || error
                    .downcast_ref::<crate::storage::StoreError>()
                    .is_some_and(crate::storage::is_local_planning_freshness_refusal))
        {
            return Err(error);
        }

        let retry = Box::pin(self.reconcile_fetched_checkout(
            marker,
            code_checkout,
            common_git_dir,
            Route::new(options.remote, progress.guard.as_mut()),
            branch,
            sync_ref,
            legacy_ref,
            existing_sync.as_deref(),
            origin_machine,
            first_fetch,
            admitted,
            diverged,
        ))
        .await;
        match retry {
            Ok(Some(base)) => Ok((base, true)),
            Ok(None) => Err(error),
            Err(cause) => Err(cause.context(error.to_string())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_fetched_checkout(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        remote: Route<'_>,
        branch: &str,
        sync_ref: &str,
        legacy_ref: &str,
        existing_sync: Option<&str>,
        origin_machine: Option<&str>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
        diverged: bool,
    ) -> Result<Option<String>> {
        // A clean checkout can already point at the remote change that
        // conflicts with unpublished SQLite text. Export from the confirmed
        // commit first, then use the ordinary isolated merge. Never treat an
        // unpublished legacy commit or an unfinished journal as remote data.
        let data = DataWorktree::observe_project(marker, &self.project_id, branch)?;
        let _lock = super::task_sync_folder_export::lock_folder(&data)?;
        self.require_clean_legacy_worktree_for_migration(&data, branch)
            .await?;
        let Some(legacy) = data.head_commit() else {
            return Ok(None);
        };
        if directory::FolderWrite::pending(&data, Some(&self.folder_write_owner()?))?.is_some()
            || load_legacy_journal_marker(common_git_dir, &self.project_id, branch)?.is_some()
        {
            return Ok(None);
        }
        let SyncEnrollment {
            basis: legacy_basis,
            profile,
            ..
        } = self.validate_sync_enrollment_and_profile(code_checkout, legacy, origin_machine)?;
        let Some((id, head)) = self.task_sync_folder_head(&profile, Utc::now())? else {
            return Ok(None);
        };
        let Some(base) = head.import_basis() else {
            return Ok(None);
        };
        if base.commit == legacy
            || existing_sync.is_some_and(|tip| tip != base.commit)
            || (!diverged && !is_ancestor_in(code_checkout, &base.commit, legacy).await?)
        {
            return Ok(None);
        }
        if diverged {
            merge_base(code_checkout, &base.commit, legacy).await?;
        }
        let SyncEnrollment {
            basis: base_basis, ..
        } =
            self.validate_sync_enrollment_and_profile(code_checkout, &base.commit, origin_machine)?;
        ensure!(
            base_basis.project_id == self.project_id
                && legacy_basis.project_id == self.project_id
                && base_basis.profile.include_notes == legacy_basis.profile.include_notes,
            "data checkout and confirmed sync basis have different projects or notes profiles"
        );
        let base = base.commit;
        let (fetched, checked) = if base_basis.memory_capable {
            self.fetch_and_check_memory_revisions(
                code_checkout,
                common_git_dir,
                remote,
                branch,
                &base,
                None,
                true,
            )
            .await?
        } else {
            (
                fetch(code_checkout, common_git_dir, remote, branch, &base).await?,
                None,
            )
        };
        let Some(tip) = fetched.as_deref() else {
            return Ok(None);
        };
        if tip != legacy && !is_ancestor_in(code_checkout, legacy, tip).await? {
            return Ok(None);
        }
        if existing_sync.is_none() {
            // Establish only the confirmed ref here. The ordinary import
            // retries pending tasks (including the fetched-tip check for
            // pending removals) before exporting unpublished planning.
            self.lock_store_at(Utc::now())?.with_folder_import_basis(
                &self.project_id,
                &profile,
                &id,
                &base,
                false,
                |_| {
                    atomic_sync_ref_tx_sync(
                        code_checkout,
                        &[
                            RefTxOp::Verify {
                                reference: legacy_ref,
                                oid: legacy,
                            },
                            RefTxOp::Create {
                                reference: sync_ref,
                                oid: &base,
                            },
                        ],
                    )
                },
            )?;
        }
        *first_fetch = PrefetchedRemote::Fetched(fetched);
        *admitted = checked;
        Ok(Some(base))
    }

    /// Finish any interrupted legacy `FolderWrite` migration/adoption whose ref
    /// CAS already settled (either at `sync_ref` tip or contained as an
    /// ancestor of `sync_ref`) before SQLite commit or journal cleanup. Never
    /// unlinks a marker belonging to another local store; refuses if another
    /// store has an unfinished recovery on the settled `sync_ref`, and returns
    /// any foreign unsettled marker so migration/adoption refuses to publish
    /// through its candidate or replace the shared marker file.
    #[allow(clippy::too_many_arguments)]
    async fn recover_settled_legacy_journal(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        legacy_checkout: &Path,
        branch: &str,
        sync_ref: &str,
        existing_sync: Option<&str>,
    ) -> Result<(Option<SyncLegacyJournalMarker>, bool)> {
        let Some(pending_marker) =
            load_legacy_journal_marker(common_git_dir, &self.project_id, branch)?
        else {
            return Ok((None, false));
        };
        let marker_path = legacy_journal_marker_path(common_git_dir, &self.project_id, branch)?;
        let settled = match existing_sync {
            Some(sync_tip) if sync_tip == pending_marker.candidate_commit => true,
            Some(sync_tip) => {
                commit_exists_in(code_checkout, &pending_marker.candidate_commit).await?
                    && is_ancestor_in(code_checkout, &pending_marker.candidate_commit, sync_tip)
                        .await?
            }
            None => false,
        };
        let owner = self.folder_write_owner()?;
        if owner != pending_marker.journal_owner {
            if settled {
                bail!(
                    "another local Engram store has an unfinished legacy task-sync journal recovery for {sync_ref} ({}); finish syncing from that store first, or inspect and remove {} if that store was retired",
                    pending_marker.candidate_commit,
                    crate::terminal_error_command(&marker_path.display().to_string())
                );
            }
            // Leave a foreign store's unsettled marker intact for its owner and
            // surface it so migration/adoption refuses to publish through its
            // candidate or replace the shared marker file.
            return Ok((Some(pending_marker), false));
        }
        if settled {
            let lookup = ExportProfile {
                include_notes: pending_marker.include_notes,
                origin_machine: None,
            };
            let now = Utc::now();
            let recorded = self.task_sync_folder_head(&lookup, now)?;
            let still_pending_in_sqlite = recorded.as_ref().is_some_and(|(id, head)| {
                id == &pending_marker.recorded_head_id
                    && matches!(head.disk, crate::storage::FolderDisk::Written { .. })
            });
            let mut confirmed = !still_pending_in_sqlite;
            if legacy_checkout.try_exists()? {
                let legacy_data = DataWorktree::observe_project(marker, &self.project_id, branch)?;
                let _legacy_lock = super::task_sync_folder_export::lock_folder(&legacy_data)?;
                if let Some(pending) = directory::FolderWrite::pending(&legacy_data, Some(&owner))?
                {
                    let same_journal = match pending.head_id.as_ref() {
                        Some(head_id) => head_id == &pending_marker.recorded_head_id,
                        None => pending.parent == pending_marker.journal_parent,
                    };
                    if same_journal {
                        if still_pending_in_sqlite {
                            let proof = self
                                .prove_settled_legacy_export_commit(
                                    code_checkout,
                                    &pending_marker.candidate_commit,
                                    &legacy_data,
                                    pending_marker.include_notes,
                                    &pending_marker.recorded_head_id,
                                    now,
                                )?
                                .with_context(|| {
                                    format!(
                                        "cannot confirm settled legacy export commit {} from pending journal in {}; inspect SQLite against {sync_ref} and remove {} if already reconciled",
                                        pending_marker.candidate_commit,
                                        legacy_data.checkout.display(),
                                        crate::terminal_error_command(&marker_path.display().to_string())
                                    )
                                })?;
                            self.confirm_export_without_retrying_pending(
                                code_checkout,
                                sync_ref,
                                &proof,
                                pending_marker.include_memories,
                                now,
                            )?;
                            directory::FolderWrite::discard(&legacy_data, Some(&owner))?;
                            confirmed = true;
                        } else {
                            directory::FolderWrite::discard(&legacy_data, Some(&owner))?;
                        }
                    }
                }
            }
            if !confirmed {
                bail!(
                    "cannot confirm settled legacy export commit {} because no matching pending FolderWrite journal is available in {}; restore the checkout/journal or inspect SQLite against {sync_ref} and remove {} if already reconciled",
                    pending_marker.candidate_commit,
                    legacy_checkout.display(),
                    crate::terminal_error_command(&marker_path.display().to_string())
                );
            }
        }
        remove_legacy_journal_marker(common_git_dir, &self.project_id, branch)?;
        Ok((None, settled))
    }

    #[allow(clippy::too_many_arguments)]
    async fn guard_foreign_legacy_marker(
        &self,
        code_checkout: &Path,
        common_git_dir: &Path,
        branch: &str,
        sync_ref: &str,
        candidate: &str,
        foreign_marker: Option<&SyncLegacyJournalMarker>,
        will_write_marker: bool,
    ) -> Result<()> {
        let Some(foreign) = foreign_marker else {
            return Ok(());
        };
        let marker_path = legacy_journal_marker_path(common_git_dir, &self.project_id, branch)?;
        let publishes_foreign_candidate = candidate == foreign.candidate_commit
            || (commit_exists_in(code_checkout, &foreign.candidate_commit).await?
                && is_ancestor_in(code_checkout, &foreign.candidate_commit, candidate).await?);
        if publishes_foreign_candidate {
            bail!(
                "another local Engram store has a pending legacy task-sync journal marker for {} on {sync_ref} (contained in {candidate}); finish syncing from that store first, or inspect and remove {} if that store was retired",
                foreign.candidate_commit,
                crate::terminal_error_command(&marker_path.display().to_string())
            );
        }
        if will_write_marker {
            bail!(
                "cannot replace another local Engram store's pending legacy task-sync journal marker for {} on {sync_ref}; finish syncing from that store first, or inspect and remove {} if that store was retired",
                foreign.candidate_commit,
                crate::terminal_error_command(&marker_path.display().to_string())
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn adopt_legacy_descendant_commit(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        legacy_checkout: &Path,
        options: &FolderSyncOptions<'_>,
        sync_ref: &str,
        legacy_ref: &str,
        sync_tip: String,
        legacy_tip: String,
        foreign_marker: Option<&SyncLegacyJournalMarker>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<String> {
        let branch = options.branch;
        let origin_machine = options.origin_machine;
        let sync_basis = directory::committed_folder_basis_in(code_checkout, &sync_tip)?
            .context("sync reference commit is missing .engram/project.json")?;
        let (legacy_data, _legacy_lock, candidate_legacy) = if legacy_checkout.try_exists()? {
            let legacy_data = DataWorktree::observe_project(marker, &self.project_id, branch)?;
            let legacy_lock = super::task_sync_folder_export::lock_folder(&legacy_data)?;
            self.require_clean_legacy_worktree_for_migration(&legacy_data, branch)
                .await?;
            let fresh_legacy = resolve_ref_oid(code_checkout, legacy_ref)
                .await?
                .context("legacy data branch disappeared during adoption")?;
            ensure!(
                is_ancestor_in(code_checkout, &sync_tip, &fresh_legacy).await?,
                "legacy data branch {legacy_ref} ({fresh_legacy}) diverged from {sync_ref} ({sync_tip}) during adoption"
            );
            (Some(legacy_data), Some(legacy_lock), fresh_legacy)
        } else {
            (None, None, legacy_tip)
        };
        if candidate_legacy == sync_tip {
            return Ok(sync_tip);
        }
        let (recorded, recorded_memory_capable) = self.read_recorded_legacy_basis(
            code_checkout,
            &candidate_legacy,
            &sync_basis.profile,
            sync_basis.memory_capable,
        )?;
        let required_memory_capable = sync_basis.memory_capable || recorded_memory_capable;
        let checkout_basis = self
            .validate_sync_enrollment_and_profile(code_checkout, &candidate_legacy, origin_machine)
            .inspect_err(|error| {
                progress.checkout_profile_error(error, Some(&sync_tip), &candidate_legacy)
            })?
            .basis;
        check_sync_candidate_profile(
            &checkout_basis,
            &self.project_id,
            sync_basis.profile.include_notes,
            required_memory_capable,
        )?;
        let include_memories = checkout_basis.memory_capable;
        if include_memories {
            self.require_sync_fast_forward_memory_publication(
                code_checkout,
                &sync_tip,
                &candidate_legacy,
            )?;
            if let Some(recorded_commit) = recorded.commit.as_deref()
                && recorded_commit != sync_tip
                && recorded_commit != candidate_legacy
            {
                self.require_sync_fast_forward_memory_publication(
                    code_checkout,
                    recorded_commit,
                    &candidate_legacy,
                )?;
            }
        }
        let legacy_recovery = self.prepare_legacy_journal_recovery(
            legacy_data.as_ref(),
            legacy_ref,
            &candidate_legacy,
            sync_basis.profile.include_notes,
            include_memories,
        )?;
        // Check fetched-tip memory immutability BEFORE the fenced
        // SQLite import and CAS so a legacy successor that forks a
        // remote revision is rejected without mutating SQLite.
        let checkout_tip = candidate_legacy;
        let (candidate_legacy, include_memories) = self
            .legacy_import_target(
                code_checkout,
                common_git_dir,
                options,
                &recorded,
                &checkout_tip,
                sync_basis.profile.include_notes,
                include_memories,
                legacy_recovery.is_some() || foreign_marker.is_some(),
                progress,
                first_fetch,
                admitted,
            )
            .await?;
        let candidate_memories_oid = if include_memories {
            Some(committed_memories_tree_oid_in(
                code_checkout,
                &candidate_legacy,
            )?)
        } else {
            None
        };
        let will_write_marker = legacy_recovery
            .as_ref()
            .is_some_and(|(recovery, _, _)| recovery.confirmation.is_some());
        self.guard_foreign_legacy_marker(
            code_checkout,
            common_git_dir,
            branch,
            sync_ref,
            &candidate_legacy,
            foreign_marker,
            will_write_marker,
        )
        .await?;
        if let Some((recovery, journal_owner, journal_parent)) = legacy_recovery.as_ref()
            && let Some(proof) = recovery.confirmation.as_ref()
        {
            save_legacy_journal_marker_atomic(
                common_git_dir,
                &self.project_id,
                branch,
                &candidate_legacy,
                sync_basis.profile.include_notes,
                include_memories,
                journal_owner.clone(),
                proof.expected.clone(),
                journal_parent.clone(),
            )?;
        }
        let (receipt, memory_bytes) = self.import_and_publish_merge_from_ref(
            code_checkout,
            sync_ref,
            &sync_tip,
            &candidate_legacy,
            include_memories,
            include_memories,
            None,
            progress,
            legacy_recovery
                .as_ref()
                .and_then(|(recovery, _, _)| recovery.confirmation.as_ref()),
            Some(&recorded.head_id),
            comparisons,
            |_meta| Ok(()),
            |outcome, _meta| {
                admit_legacy_outcome(outcome)
                    .with_context(|| format!("legacy descendant commit {candidate_legacy} failed pre-CAS importer admission"))?;
                atomic_sync_ref_tx_sync(
                    code_checkout,
                    &[
                        RefTxOp::Verify {
                            reference: legacy_ref,
                            oid: &checkout_tip,
                        },
                        RefTxOp::Update {
                            reference: sync_ref,
                            new_oid: &candidate_legacy,
                            old_oid: &sync_tip,
                        },
                    ],
                )
                .context("adopt legacy descendant commit onto the sync branch reference")?;
                #[cfg(test)]
                if let Some(hook) =
                    super::task_sync_conflict::AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT
                        .with(std::cell::Cell::take)
                {
                    hook()?;
                }
                Ok(())
            },
            Utc::now(),
        )?;
        if let (Some(data), Some((recovery, _, _))) =
            (legacy_data.as_ref(), legacy_recovery.as_ref())
        {
            #[cfg(test)]
            if let Some(hook) =
                super::task_sync_conflict::AFTER_LEGACY_MIGRATION_COMMIT_BEFORE_JOURNAL_FINISH
                    .with(std::cell::Cell::take)
            {
                hook()?;
            }
            recovery.finish(data)?;
            remove_legacy_journal_marker(common_git_dir, &self.project_id, branch)?;
        }
        if include_memories
            && !receipt.memory_partial
            && let Some(oid) = candidate_memories_oid
        {
            *verified_memory_tree = Some((oid, memory_bytes));
        }
        Ok(candidate_legacy)
    }

    // First-time transition from legacy `refs/heads/<branch>` + `MAIN/.engram-data`:
    // hold the shared legacy folder lock, refuse any open merge or uncommitted
    // files, prove and confirm any pending `FolderWrite` journal, validate the
    // legacy tip against SQLite's recorded committed basis (preserving memory
    // capability, immutable revisions, and tombstones) and against the fetched
    // remote tip, then fence SQLite admission and atomic `Verify(legacy_ref)` +
    // `Create(sync_ref)` in one write transaction.
    #[allow(clippy::too_many_arguments)]
    async fn migrate_legacy_branch_to_sync_ref(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        legacy_checkout: &Path,
        options: &FolderSyncOptions<'_>,
        sync_ref: &str,
        legacy_ref: &str,
        foreign_marker: Option<&SyncLegacyJournalMarker>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<String> {
        let branch = options.branch;
        let origin_machine = options.origin_machine;
        let (legacy_data, _legacy_lock, tip) = if legacy_checkout.try_exists()? {
            let legacy_data = DataWorktree::observe_project(marker, &self.project_id, branch)?;
            let legacy_lock = super::task_sync_folder_export::lock_folder(&legacy_data)?;
            self.require_clean_legacy_worktree_for_migration(&legacy_data, branch)
                .await?;
            let tip = resolve_ref_oid(code_checkout, legacy_ref)
                .await?
                .context("initialize and import the committed data folder before syncing")?;
            (Some(legacy_data), Some(legacy_lock), tip)
        } else {
            let tip = resolve_ref_oid(code_checkout, legacy_ref)
                .await?
                .context("initialize and import the committed data folder before syncing")?;
            (None, None, tip)
        };
        let legacy_basis = self
            .validate_sync_enrollment_and_profile(code_checkout, &tip, origin_machine)
            .inspect_err(|error| progress.checkout_profile_error(error, None, &tip))?
            .basis;
        let (recorded, recorded_memory_capable) = self.read_recorded_legacy_basis(
            code_checkout,
            &tip,
            &legacy_basis.profile,
            legacy_basis.memory_capable,
        )?;
        check_sync_candidate_profile(
            &legacy_basis,
            &self.project_id,
            legacy_basis.profile.include_notes,
            recorded_memory_capable,
        )?;
        let include_memories = legacy_basis.memory_capable;
        if include_memories
            && let Some(recorded_commit) = recorded.commit.as_deref()
            && recorded_commit != tip
        {
            self.require_sync_fast_forward_memory_publication(
                code_checkout,
                recorded_commit,
                &tip,
            )?;
        }
        let legacy_recovery = self.prepare_legacy_journal_recovery(
            legacy_data.as_ref(),
            legacy_ref,
            &tip,
            legacy_basis.profile.include_notes,
            include_memories,
        )?;
        let checkout_tip = tip;
        let (tip, include_memories) = self
            .legacy_import_target(
                code_checkout,
                common_git_dir,
                options,
                &recorded,
                &checkout_tip,
                legacy_basis.profile.include_notes,
                include_memories,
                legacy_recovery.is_some() || foreign_marker.is_some(),
                progress,
                first_fetch,
                admitted,
            )
            .await?;
        let tip_memories_oid = if include_memories {
            Some(committed_memories_tree_oid_in(code_checkout, &tip)?)
        } else {
            None
        };
        let will_write_marker = legacy_recovery
            .as_ref()
            .is_some_and(|(recovery, _, _)| recovery.confirmation.is_some());
        self.guard_foreign_legacy_marker(
            code_checkout,
            common_git_dir,
            branch,
            sync_ref,
            &tip,
            foreign_marker,
            will_write_marker,
        )
        .await?;
        if let Some((recovery, journal_owner, journal_parent)) = legacy_recovery.as_ref()
            && let Some(proof) = recovery.confirmation.as_ref()
        {
            save_legacy_journal_marker_atomic(
                common_git_dir,
                &self.project_id,
                branch,
                &tip,
                legacy_basis.profile.include_notes,
                include_memories,
                journal_owner.clone(),
                proof.expected.clone(),
                journal_parent.clone(),
            )?;
        }
        let (receipt, memory_bytes) = self.import_and_publish_merge_from_ref(
            code_checkout,
            legacy_ref,
            &checkout_tip,
            &tip,
            include_memories,
            include_memories,
            None,
            progress,
            legacy_recovery
                .as_ref()
                .and_then(|(recovery, _, _)| recovery.confirmation.as_ref()),
            Some(&recorded.head_id),
            comparisons,
            |_meta| Ok(()),
            |outcome, _meta| {
                admit_legacy_outcome(outcome).with_context(|| {
                    format!("legacy migration commit {tip} failed pre-CAS importer admission")
                })?;
                atomic_sync_ref_tx_sync(
                    code_checkout,
                    &[
                        RefTxOp::Verify {
                            reference: legacy_ref,
                            oid: &checkout_tip,
                        },
                        RefTxOp::Create {
                            reference: sync_ref,
                            oid: &tip,
                        },
                    ],
                )
                .context("create sync branch reference from admitted legacy commit")?;
                #[cfg(test)]
                if let Some(hook) =
                    super::task_sync_conflict::AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT
                        .with(std::cell::Cell::take)
                {
                    hook()?;
                }
                Ok(())
            },
            Utc::now(),
        )?;
        if let (Some(data), Some((recovery, _, _))) =
            (legacy_data.as_ref(), legacy_recovery.as_ref())
        {
            #[cfg(test)]
            if let Some(hook) =
                super::task_sync_conflict::AFTER_LEGACY_MIGRATION_COMMIT_BEFORE_JOURNAL_FINISH
                    .with(std::cell::Cell::take)
            {
                hook()?;
            }
            recovery.finish(data)?;
            remove_legacy_journal_marker(common_git_dir, &self.project_id, branch)?;
        }
        if include_memories
            && !receipt.memory_partial
            && let Some(oid) = tip_memories_oid
        {
            *verified_memory_tree = Some((oid, memory_bytes));
        }
        Ok(tip)
    }

    fn read_recorded_legacy_basis(
        &self,
        code_checkout: &Path,
        candidate_commit: &str,
        profile: &ExportProfile,
        candidate_memory_capable: bool,
    ) -> Result<(RecordedSyncBasis, bool)> {
        let now = Utc::now();
        let (recorded_head_id, head) = self
            .task_sync_folder_head(profile, now)?
            .filter(|(_, head)| {
                head.source.is_some() || !matches!(head.disk, crate::storage::FolderDisk::Unbound)
            })
            .context("import the committed data folder to enroll this host before syncing")?;
        let recorded_basis_commit = self
            .folder_import_source(&head, now)?
            .map(|basis| basis.commit);
        let recorded_memory_capable =
            if let Some(recorded_commit) = recorded_basis_commit.as_deref() {
                if recorded_commit == candidate_commit {
                    candidate_memory_capable
                } else {
                    check_commit_in(code_checkout, recorded_commit)?;
                    directory::committed_folder_basis_in(code_checkout, recorded_commit)?
                        .is_some_and(|basis| basis.memory_capable)
                }
            } else {
                false
            };
        Ok((
            RecordedSyncBasis {
                head_id: recorded_head_id,
                commit: recorded_basis_commit,
                last_import: head.source.map(|source| source.commit),
                pending: head.pending.into_keys().collect(),
            },
            recorded_memory_capable,
        ))
    }

    fn prepare_legacy_journal_recovery(
        &self,
        legacy_data: Option<&DataWorktree>,
        legacy_ref: &str,
        candidate_commit: &str,
        include_notes: bool,
        include_memories: bool,
    ) -> Result<
        Option<(
            super::task_sync_folder_export::FolderImportRecovery,
            crate::ObjectId,
            Option<directory::ExportParent>,
        )>,
    > {
        let Some(data) = legacy_data else {
            return Ok(None);
        };
        let owner = self.folder_write_owner()?;
        let Some(pending) = directory::FolderWrite::pending(data, Some(&owner))? else {
            return Ok(None);
        };
        ensure!(
            data.head_commit() == Some(candidate_commit),
            "legacy data worktree {} HEAD ({:?}) does not match {legacy_ref} ({candidate_commit}) while a pending export journal exists; reconcile the legacy checkout before syncing",
            data.checkout.display(),
            data.head_commit(),
        );
        let scope = if include_memories {
            super::task_sync_folder_export::FolderImportScope::TasksAndMemories
        } else {
            super::task_sync_folder_export::FolderImportScope::TasksOnly
        };
        let recovery =
            self.prepare_folder_import(data, None, include_notes, scope, false, false, Utc::now())?;
        ensure!(
            recovery.confirmation.is_some(),
            "finish or confirm the pending task-sync export journal in {} before syncing",
            data.checkout.display()
        );
        Ok(Some((recovery, owner, pending.parent)))
    }

    async fn require_clean_legacy_worktree_for_migration(
        &self,
        legacy_data: &DataWorktree,
        branch: &str,
    ) -> Result<()> {
        ensure!(
            !legacy_data.git_directory.join("MERGE_HEAD").try_exists()?,
            "finish or abort the open merge (MERGE_HEAD) in {} before migrating sync to refs/engram/data/{branch}",
            legacy_data.checkout.display()
        );
        let overrides = filter_and_merge_overrides_in(&legacy_data.checkout)?;
        let mut status_args: Vec<&str> = overrides.iter().map(String::as_str).collect();
        status_args.extend([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        let status = ordinary::checked(
            git::command(&legacy_data.checkout, &status_args),
            "check legacy data worktree cleanliness before migration",
        )
        .await?;
        ensure!(
            status.is_empty(),
            "finish or preserve uncommitted changes in {} before migrating sync to refs/engram/data/{branch}",
            legacy_data.checkout.display()
        );
        directory::FolderWrite::require_no_unowned_journal(legacy_data)?;
        Ok(())
    }

    fn require_sync_memory_publication(
        &self,
        repo: &Path,
        incoming: &str,
        local: &str,
    ) -> Result<()> {
        let retired = git::memory_publication_retirements(repo, &self.project_id, incoming, local)?;
        if !retired.is_empty() {
            self.read_store_at(Utc::now())?
                .require_known_memory_retirements(&self.project_id, &retired)?;
        }
        Ok(())
    }

    fn require_sync_fast_forward_memory_publication(
        &self,
        repo: &Path,
        previous_tip: &str,
        incoming: &str,
    ) -> Result<()> {
        let context = || MemoryComparison::new(previous_tip, incoming);
        let retired =
            git::memory_fast_forward_retirements(repo, &self.project_id, previous_tip, incoming)
                .with_context(context)?;
        if !retired.is_empty() {
            self.read_store_at(Utc::now())?
                .require_known_memory_retirements(&self.project_id, &retired)
                .with_context(context)?;
        }
        Ok(())
    }

    fn require_sync_merge_memory_publication(
        &self,
        repo: &Path,
        local_parent: &str,
        incoming_parent: &str,
        merged: &str,
    ) -> Result<()> {
        self.require_sync_memory_publication(repo, incoming_parent, merged)?;
        let retired = git::memory_merge_local_parent_retirements(
            repo,
            &self.project_id,
            local_parent,
            incoming_parent,
            merged,
        )?;
        if !retired.is_empty() {
            self.read_store_at(Utc::now())?
                .require_known_memory_retirements(&self.project_id, &retired)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn import_sync_folder(
        &self,
        data: &DataWorktree,
        include_memories: bool,
        on_retirement: &impl Fn(&ImportOutcome),
        confirming_holds: Option<&BTreeSet<WorkId>>,
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<Vec<TaskSyncTaskResult>> {
        let receipt = if include_memories {
            let fence = crate::task_sync::memories::directory::publication_lock(data)?;
            let options = std::collections::BTreeMap::new();
            self.import_task_sync_data_folder_with_shared_memories_observed(
                data,
                None,
                false,
                false,
                &fence,
                &options,
                Some(on_retirement),
                None,
                comparisons,
                Utc::now(),
            )?
        } else {
            self.import_task_sync_data_folder_observed(
                data,
                None,
                false,
                false,
                None,
                None,
                comparisons,
                Utc::now(),
            )?
        };
        let unapplied_tasks = receipt
            .result
            .tasks
            .into_iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .collect::<Vec<_>>();
        if !receipt.memory_partial
            && unapplied_tasks
                .iter()
                .all(|task| task_hold_admitted(task, confirming_holds))
        {
            return Ok(unapplied_tasks);
        }
        bail!("import_sync_folder had unapplied tasks or memories")
    }

    #[allow(clippy::too_many_arguments)]
    fn import_sync_commit(
        &self,
        repo: &Path,
        sync_ref: &str,
        commit_oid: &str,
        include_memories: bool,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        confirming_holds: Option<&BTreeSet<WorkId>>,
        confirmation: Option<&FolderExportConfirmation>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: Option<&mut Option<(Option<String>, u64)>>,
    ) -> Result<Vec<TaskSyncTaskResult>> {
        self.import_sync_commit_with_basis(
            repo,
            sync_ref,
            commit_oid,
            include_memories,
            None,
            None,
            progress,
            confirming_holds,
            confirmation,
            comparisons,
            verified_memory_tree,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn import_sync_commit_with_basis(
        &self,
        repo: &Path,
        sync_ref: &str,
        commit_oid: &str,
        include_memories: bool,
        known_basis: Option<(&directory::FolderBasis, &crate::ObjectId)>,
        captured_memories: Option<
            &mut Option<(
                String,
                std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
            )>,
        >,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        confirming_holds: Option<&BTreeSet<WorkId>>,
        confirmation: Option<&FolderExportConfirmation>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: Option<&mut Option<(Option<String>, u64)>>,
    ) -> Result<Vec<TaskSyncTaskResult>> {
        let incoming_memories_oid = if include_memories {
            Some(committed_memories_tree_oid_in(repo, commit_oid)?)
        } else {
            None
        };
        let cached_bytes = incoming_memories_oid.as_ref().and_then(|oid| {
            verified_memory_tree
                .as_deref()
                .and_then(|slot| slot.as_ref())
                .filter(|(cached_oid, _)| cached_oid == oid)
                .map(|(_, bytes)| *bytes)
        });
        let read_memories = include_memories && cached_bytes.is_none();
        let (receipt, memory_bytes) = self.import_task_sync_commit_from_ref(
            repo,
            sync_ref,
            commit_oid,
            include_memories,
            read_memories,
            cached_bytes,
            known_basis,
            captured_memories,
            progress,
            confirmation,
            comparisons,
            Utc::now(),
        )?;
        if include_memories
            && !receipt.memory_partial
            && let (Some(oid), Some(slot)) = (incoming_memories_oid, verified_memory_tree)
        {
            *slot = Some((oid, memory_bytes));
        }
        report_committed_import(
            receipt,
            confirming_holds,
            known_basis.is_some() && progress.released.is_none(),
        )
    }

    // Export independent planning against the confirmed Git tree.
    // Keep held edits and removals pending until the merge can compare
    // them with the peer's current versions.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_pending_merge(
        &self,
        repo: &Path,
        common_git_dir: &Path,
        branch: &str,
        sync_ref: &str,
        sync_tip: &mut String,
        incoming: &str,
        profile: &ExportProfile,
        basis: &directory::FolderBasis,
        expected: &crate::ObjectId,
        released: &mut Vec<ReleasedTask>,
        comparisons: Option<&mut TaskComparisonOutput>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Option<crate::ObjectId>> {
        let now = Utc::now();
        let (id, head) = self
            .task_sync_folder_head(profile, now)?
            .context("missing SQLite basis for pending tasks")?;
        ensure!(
            &id == expected,
            "SQLite basis moved during sync. Retry sync"
        );
        let Some(parent) = head
            .import_basis()
            .filter(|source| source.commit == *sync_tip)
        else {
            // A provisional manual write still needs its recovery import.
            return Ok(None);
        };
        if head.unexported.is_empty()
            && self
                .read_store_at(now)?
                .task_sync_project_cut(&self.project_id)?
                == head.cut
        {
            return Ok(Some(id));
        }
        let mut planning = PendingPlanning::default();
        let result = self
            .export_sync_ref(
                repo,
                common_git_dir,
                branch,
                sync_ref,
                sync_tip,
                profile,
                basis.memory_capable,
                Some(basis),
                None,
                progress,
                ExportImport::DeferUntilMerge {
                    head: &id,
                    incoming,
                    planning: &mut planning,
                },
                None,
                verified_memory_tree,
            )
            .await;
        if let Err(error) = result {
            let Some(overlap) = planning.active.filter(|_| {
                matches!(
                    error.downcast_ref(),
                    Some(crate::storage::StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::ActiveRun,
                        ..
                    })
                )
            }) else {
                progress.comparison_failed(sync_tip, incoming);
                return Err(error);
            };
            let id = overlap.task;
            let detail =
                match compare_active_task(repo, sync_tip, incoming, basis, overlap, comparisons)
                    .await
                {
                    Ok(detail) if detail.is_empty() => return Err(error),
                    Ok(detail) => format!("the pre-merge export is paused{detail}"),
                    Err(cause) => {
                        progress.comparison_failed(sync_tip, incoming);
                        format!("could not compare the held task: {cause:#}")
                    }
                };
            return Err(
                anyhow::Error::new(TaskSyncRefusal::ActiveRun.invalid(detail))
                    .context(ActiveRunHold::Held(id.0)),
            );
        }
        *released = planning.released;
        if *sync_tip == parent.commit {
            return Ok(Some(id));
        }
        let (id, confirmed) = self
            .task_sync_folder_head(profile, Utc::now())?
            .context("missing confirmed export head")?;
        ensure!(
            confirmed
                .import_basis()
                .is_some_and(|source| source.commit == *sync_tip),
            "SQLite basis moved after export. Retry sync"
        );
        // Independent exports advance the private parent. The pending
        // files remain held and any temporary additions are omitted
        // from the merge operand.
        for entry in released {
            entry.comparison.incoming_commit.clone_from(sync_tip);
        }
        Ok(Some(id))
    }

    #[allow(clippy::too_many_arguments)]
    async fn export_sync_ref(
        &self,
        repo: &Path,
        common_git_dir: &Path,
        branch: &str,
        sync_ref: &str,
        sync_tip: &mut String,
        profile: &ExportProfile,
        include_memories: bool,
        known_basis: Option<&directory::FolderBasis>,
        known_memories: Option<
            &std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>,
        >,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        mut import: ExportImport<'_>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<(Vec<WithheldKey>, Vec<WithheldTask>)> {
        let now = Utc::now();
        let selection_holds = match &import {
            ExportImport::RetryHolds(tasks) => tasks
                .iter()
                .filter(|row| row.reason.as_deref() == Some("selected_planning_pending"))
                .map(|row| row.task)
                .collect(),
            ExportImport::DeferUntilMerge { .. } => BTreeSet::new(),
        };
        let position = if include_memories && progress.guard.is_some() {
            Some(
                self.read_store_at(now)?
                    .sync_memory_position(&self.project_id)?,
            )
        } else {
            None
        };
        let plan = self.plan_sync_ref_export_with_basis(
            repo,
            sync_ref,
            sync_tip,
            profile,
            include_memories,
            known_basis,
            known_memories,
            &selection_holds,
            match &mut import {
                ExportImport::DeferUntilMerge {
                    incoming, planning, ..
                } => Some((*incoming, &mut **planning)),
                ExportImport::RetryHolds(_) => None,
            },
            now,
        )?;
        if let Some(guard) = &mut progress.guard {
            guard.export = Some((plan.cut, position));
        }
        progress.opening.deferred = plan.deferred;
        let Some(planned) = plan.admitted else {
            // A pending file is excluded from export. Even an empty plan
            // can observe a release or a new claim after merge admission.
            if let ExportImport::RetryHolds(tasks) = import
                && let Some(merge) = &progress.deferred_merge
            {
                let confirming = merge.held.clone();
                *tasks = self.import_sync_commit(
                    repo,
                    sync_ref,
                    sync_tip,
                    include_memories,
                    progress,
                    Some(&confirming),
                    None,
                    comparisons,
                    Some(verified_memory_tree),
                )?;
            }
            return Ok((plan.withheld, plan.withheld_tasks));
        };
        let confirming_holds = match &import {
            ExportImport::RetryHolds(tasks) => tasks.iter().map(|task| task.task).collect(),
            ExportImport::DeferUntilMerge { head: id, .. } => {
                ensure!(
                    planned.next_head.previous.as_ref() == Some(*id),
                    "SQLite basis moved before export. Retry sync"
                );
                BTreeSet::new()
            }
        };
        if let ExportImport::DeferUntilMerge { incoming, .. } = &import
            && planned
                .changes
                .keys()
                .any(|id| planned.next_head.pending.contains_key(id))
        {
            // A temporary parent with pending endpoints must be followed
            // by an isolated merge with a compatible peer.
            require_sync_git_version(repo).await?;
            let bases = all_merge_bases(repo, sync_tip, incoming).await?;
            check_merge_profiles(
                repo,
                known_basis.context("missing pending merge basis")?,
                include_memories,
                incoming,
                &bases,
            )?;
        }
        let admin_dir = sync_admin_dir(common_git_dir)?;
        // Enforce effective committed `.engram/.gitignore` and repo ignore
        // rules on every newly added path BEFORE building or publishing blobs.
        check_added_paths_not_ignored_in(
            repo,
            common_git_dir,
            &admin_dir,
            sync_tip.as_str(),
            &planned.added_paths,
            IgnorePolicySource::FromBaseCommit,
        )
        .await?;

        #[cfg(test)]
        if let Some(hook) =
            super::task_sync_conflict::BEFORE_EXPORT_STAGE.with(std::cell::Cell::take)
        {
            hook()?;
        }
        let tree = build_tree_from_admitted_paths(
            repo,
            &admin_dir,
            Some(sync_tip.as_str()),
            &planned.paths,
        )
        .await?;
        let new_commit = commit_tree_in(
            repo,
            &tree,
            &[sync_tip.as_str()],
            "Export project task data",
        )
        .await?;

        // Pin `new_commit` before writing the intent so `git gc` cannot prune
        // it while a post-CAS-error recovery is pending, then persist the
        // write-ahead export intent BEFORE CAS `update-ref`. Refuse to clobber
        // another local store's pending export intent/pin.
        let export_owner = self.folder_write_owner()?;
        if let Some(existing) = load_export_intent(common_git_dir, &self.project_id, branch)?
            && existing.owner != export_owner
        {
            let intent_path = export_intent_path(common_git_dir, &self.project_id, branch)?;
            bail!(
                "cannot overwrite another local Engram store's pending export intent for {sync_ref} ({}); finish syncing from that store first, or inspect and remove {} if that store was retired",
                existing.planned_commit_oid,
                crate::terminal_error_command(&intent_path.display().to_string())
            );
        }
        pin_export_planned_commit(repo, &self.project_id, branch, &new_commit).await?;
        let intent = SyncExportIntent {
            schema_version: 1,
            owner: export_owner,
            project_id: self.project_id.clone(),
            branch: branch.to_owned(),
            sync_ref: sync_ref.to_owned(),
            parent_oid: sync_tip.clone(),
            planned_commit_oid: new_commit.clone(),
            next_head: planned.next_head.clone(),
            task_bytes: planned.task_bytes,
            changed_ids: planned.changes.keys().copied().collect(),
            include_memories,
            confirming_holds: confirming_holds.clone(),
        };
        save_export_intent_atomic(common_git_dir, &intent)?;

        // Validate `planned.next_head.previous` inside SQLite's `BEGIN IMMEDIATE`
        // publication transaction BEFORE advancing `sync_ref` via CAS, so a
        // concurrent manual export that already moved SQLite's `FolderHead`
        // fails closed with `BaselineHeadMoved` without ever advancing `sync_ref`.
        // Keep the write-ahead export intent on disk if publication fails after
        // CAS (for example a crash or ambiguous Git failure) so the next sync's
        // `recover_pending_export_intent` finishes cleanly from settled Git state.
        let expected_old_tip = sync_tip.clone();
        #[cfg(test)]
        if let Some(hook) =
            super::task_sync_conflict::BEFORE_EXPORT_PUBLISH.with(std::cell::Cell::take)
        {
            hook()?;
        }
        let confirmation = self.publish_and_confirm_sync_ref_export_parts(
            &new_commit,
            planned.next_head,
            planned.task_bytes,
            planned.changes,
            include_memories,
            now,
            || {
                atomic_sync_ref_tx_sync(
                    repo,
                    &[RefTxOp::Update {
                        reference: sync_ref,
                        new_oid: &new_commit,
                        old_oid: &expected_old_tip,
                    }],
                )
                .context("advance the sync branch reference")?;
                #[cfg(test)]
                if let Some(hook) = super::task_sync_conflict::AFTER_EXPORT_CAS_BEFORE_CONFIRM
                    .with(std::cell::Cell::take)
                {
                    hook()?;
                }
                Ok(())
            },
        )?;
        sync_tip.clone_from(&new_commit);
        if let Some(report) = progress.applied.deferred.last_mut() {
            report.pending_candidate = Some(new_commit.clone());
        }
        #[cfg(test)]
        if let Some(hook) = super::task_sync_conflict::AFTER_EXPORT_CONFIRM_BEFORE_IMPORT
            .with(std::cell::Cell::take)
        {
            hook()?;
        }
        match import {
            ExportImport::DeferUntilMerge { .. } => self.confirm_export_without_retrying_pending(
                repo,
                sync_ref,
                &confirmation,
                include_memories,
                Utc::now(),
            )?,
            ExportImport::RetryHolds(held_tasks) => {
                *held_tasks = self.import_sync_commit(
                    repo,
                    sync_ref,
                    &new_commit,
                    include_memories,
                    progress,
                    Some(&confirming_holds),
                    Some(&confirmation),
                    comparisons,
                    Some(verified_memory_tree),
                )?
            }
        }
        remove_export_intent(common_git_dir, &self.project_id, branch)?;
        let _ = unpin_export_planned_commit(repo, &self.project_id, branch).await;
        Ok((plan.withheld, plan.withheld_tasks))
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_and_publish_fast_forward_commit(
        &self,
        repo: &Path,
        sync_ref: &str,
        previous_tip: &str,
        incoming: &str,
        expected_include_notes: bool,
        local_memories: bool,
        merge_basis: MergeBasis<'_>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        confirming_holds: Option<&BTreeSet<WorkId>>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Vec<TaskSyncTaskResult>> {
        let (incoming_memories, memories_changed) = admit_fast_forward_layout_and_evidence(
            repo,
            &self.project_id,
            previous_tip,
            incoming,
            expected_include_notes,
            local_memories,
        )?;
        let include_memories = local_memories || incoming_memories;
        if include_memories && (memories_changed || local_memories != incoming_memories) {
            self.require_sync_fast_forward_memory_publication(repo, previous_tip, incoming)?;
        }
        let incoming_memories_oid = if include_memories {
            Some(committed_memories_tree_oid_in(repo, incoming)?)
        } else {
            None
        };
        // A previous partial import may have deferred a key until its
        // task arrives. Unchanged Git bytes alone cannot confirm admission.
        let cached_bytes = if memories_changed || matches!(merge_basis, MergeBasis::Replay(_)) {
            None
        } else {
            incoming_memories_oid.as_ref().and_then(|oid| {
                verified_memory_tree
                    .as_ref()
                    .filter(|(cached_oid, _)| cached_oid == oid)
                    .map(|(_, bytes)| *bytes)
            })
        };
        let read_memories = include_memories && cached_bytes.is_none();
        let full_admitted = std::cell::Cell::new(false);
        let retirement_checked = std::cell::Cell::new(false);
        let (receipt, memory_bytes) = self.import_and_publish_merge_from_ref(
            repo,
            sync_ref,
            previous_tip,
            incoming,
            include_memories,
            read_memories,
            cached_bytes,
            progress,
            None,
            merge_basis.expected_head(),
            comparisons,
            |meta| {
                // Run known snapshot-level Git checks BEFORE acquiring SQLite's
                // write lock so concurrent local writers do not wait on O(tree)
                // Git blob reads.
                // Replay spans more than the final Git step. Admit its
                // entire target here once, including retirement targets.
                if matches!(merge_basis, MergeBasis::Replay(_)) || (meta.structural_changes && meta.pre_tx_diverged) {
                    admit_sync_candidate_commit(
                        repo,
                        &self.project_id,
                        incoming,
                        expected_include_notes,
                        local_memories,
                    )?;
                    full_admitted.set(true);
                    retirement_checked.set(true);
                } else if include_memories && (memories_changed || meta.git_removals) {
                    admit_memory_retirement_targets_in(repo, &self.project_id, incoming)?;
                    retirement_checked.set(true);
                }
                Ok(())
            },
            |outcome, meta| {
                let unapplied_tasks = outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|task| task.status != TaskSyncTaskStatus::Applied)
                    .collect::<Vec<_>>();
                // A fast-forward also records a new active run hold atomically
                // with the ref advance. The post-import check still reports it.
                let fast_forward_rejected: Vec<&TaskSyncTaskResult> = unapplied_tasks
                    .iter()
                    .copied()
                    .filter(|task| {
                        !(task_hold_admitted(task, None)
                            || (task.status == TaskSyncTaskStatus::Held
                                && task.reason.as_deref() == Some("active_run")))
                    })
                    .collect();
                if memory_refused(&outcome.memories) || !fast_forward_rejected.is_empty() {
                    let reason = first_outcome_unapplied_reason(
                        &outcome.memories,
                        fast_forward_rejected.iter().copied(),
                    );
                    let message = format!(
                        "fast-forward candidate commit {incoming} failed pre-CAS admission: {reason}"
                    );
                    return Err(completion_admission_error(
                        CompletionImportStage::FastForward,
                        &fast_forward_rejected,
                        &outcome.result.tasks,
                        message,
                    ));
                }
                // Fallback for local divergence or holds newly discovered inside
                // the SQLite write transaction (for example a local edit committed
                // after `pre_tx_diverged` was sampled).
                let in_tx_diverged = meta.pre_tx_diverged
                    || !outcome.head.unexported.is_empty()
                    || !unapplied_tasks.is_empty();
                if !full_admitted.get() && meta.structural_changes && in_tx_diverged {
                    admit_sync_candidate_commit(
                        repo,
                        &self.project_id,
                        incoming,
                        expected_include_notes,
                        local_memories,
                    )?;
                } else if !full_admitted.get()
                    && !retirement_checked.get()
                    && include_memories
                    && (memories_changed || meta.git_removals)
                {
                    admit_memory_retirement_targets_in(repo, &self.project_id, incoming)?;
                }
                commit_sync_tip(repo, sync_ref, previous_tip, incoming, meta.has_task_removals)
                .context("advance the sync branch reference")
            },
            Utc::now(),
        )?;
        if include_memories
            && !receipt.memory_partial
            && let Some(oid) = incoming_memories_oid
        {
            *verified_memory_tree = Some((oid, memory_bytes));
        }
        report_committed_import(receipt, confirming_holds, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_and_publish_merge_commit(
        &self,
        repo: &Path,
        sync_ref: &str,
        expected_ref_tip: &str,
        candidate: &str,
        admission: MergeAdmission<'_>,
        replay_head: Option<&crate::ObjectId>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        confirming_holds: Option<&BTreeSet<WorkId>>,
        fresh: Option<&FreshMerge<'_>>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> std::result::Result<Vec<TaskSyncTaskResult>, MergeDryRunFailure> {
        let include_memories = admission.memories();
        let memories_changed = if let MergeAdmission::FromTip { source, basis } = admission {
            let (memories, changed) = admit_fast_forward_layout_and_evidence(
                repo,
                &self.project_id,
                expected_ref_tip,
                candidate,
                basis.profile.include_notes,
                include_memories,
            )
            .map_err(MergeDryRunFailure::Other)?;
            if memories != include_memories || (changed && source == expected_ref_tip) {
                return Err(MergeDryRunFailure::Other(anyhow::anyhow!(
                    "released task planning changed the memory component"
                )));
            }
            changed
        } else {
            false
        };
        let candidate_memories_oid = if include_memories {
            Some(
                committed_memories_tree_oid_in(repo, candidate)
                    .map_err(MergeDryRunFailure::Other)?,
            )
        } else {
            None
        };
        if let MergeAdmission::FromTip { source, .. } = admission
            && source != expected_ref_tip
            && let Some(oid) = &candidate_memories_oid
        {
            // A held task merge over a fast-forward must retain the
            // descendant's exact memory tree. Check its history just
            // as on an ordinary fast-forward, including retirements.
            if source != candidate
                && &committed_memories_tree_oid_in(repo, source)
                    .map_err(MergeDryRunFailure::Other)?
                    != oid
            {
                return Err(MergeDryRunFailure::Other(anyhow::anyhow!(
                    "released task planning changed the peer memory tree"
                )));
            }
            if memories_changed {
                self.require_sync_fast_forward_memory_publication(repo, expected_ref_tip, source)
                    .map_err(classify_merge_admission_error)?;
            }
        }
        let cached_bytes = candidate_memories_oid.as_ref().and_then(|oid| {
            verified_memory_tree
                .as_ref()
                .filter(|(cached_oid, _)| cached_oid == oid)
                .map(|(_, bytes)| *bytes)
        });
        let read_memories = include_memories && cached_bytes.is_none();
        // Track whether a failure inside `before_commit` should return directly
        // to the caller (local task hold or ref CAS mismatch) instead of
        // opening an isolated conflict directory.
        let mut direct_failure = false;
        #[cfg(test)]
        if let Some(hook) =
            super::task_sync_conflict::BEFORE_DIVERGENT_MERGE_ADMIT.with(std::cell::Cell::take)
        {
            hook().map_err(MergeDryRunFailure::HoldOnly)?;
        }
        let mut deferral = None;
        let result = self.import_and_publish_merge_from_ref(
            repo,
            sync_ref,
            expected_ref_tip,
            candidate,
            include_memories,
            read_memories,
            cached_bytes,
            progress,
            None,
            replay_head,
            comparisons,
            |meta| {
                if let MergeAdmission::FromTip { basis, .. } = admission {
                    if meta.structural_changes {
                        admit_sync_candidate_commit(
                            repo, &self.project_id, candidate, basis.profile.include_notes, include_memories,
                        )?;
                    } else if memories_changed {
                        admit_memory_retirement_targets_in(repo, &self.project_id, candidate)?;
                    }
                }
                Ok(())
            },
            |outcome, meta| {
                let rejected_tasks: Vec<&TaskSyncTaskResult> = outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|task| {
                        task.status != TaskSyncTaskStatus::Applied
                            && !task_hold_admitted(task, confirming_holds)
                    })
                    .collect();
                let memory_failure = memory_refused(&outcome.memories);
                if let Some(merge) = fresh && !memory_failure && !rejected_tasks.is_empty() {
                    deferral = merge.admit(repo, candidate, &rejected_tasks, outcome)
                        .inspect_err(|_| direct_failure = true)?;
                }
                if memory_failure || (!rejected_tasks.is_empty() && deferral.is_none()) {
                    direct_failure = !memory_failure
                        && rejected_tasks
                            .iter()
                            .all(|task| task.status == TaskSyncTaskStatus::Held);
                    let active = rejected_tasks.iter()
                        .find(|task| task.reason.as_deref() == Some("active_run"))
                        .map(|task| task.task.0);
                    let reason = first_outcome_unapplied_reason(&outcome.memories, rejected_tasks.iter().copied());
                    let message = format!("merge candidate commit {candidate} failed pre-CAS importer admission: {reason}");
                    if direct_failure && let Some(id) = active {
                        return Err(anyhow::Error::new(TaskSyncRefusal::ActiveRun.invalid(message))
                            .context(ActiveRunHold::Held(id)));
                    }
                    return Err(completion_admission_error(
                        CompletionImportStage::Merge,
                        &rejected_tasks,
                        &outcome.result.tasks,
                        message,
                    ));
                }
                if let Err(err) = commit_sync_tip(repo, sync_ref, expected_ref_tip, candidate, meta.has_task_removals)
                .context("advance the sync branch reference")
                {
                    direct_failure = true;
                    return Err(err);
                }
                #[cfg(test)]
                if let Some(hook) =
                    super::task_sync_conflict::AFTER_DIVERGENT_MERGE_CAS.with(std::cell::Cell::take)
                {
                    hook()?;
                }
                Ok(())
            },
            Utc::now(),
        );
        match result {
            Ok((receipt, memory_bytes)) => {
                if let Some(merge) = deferral {
                    // If a retry creates a fresh hold, its candidate belongs
                    // to this new receipt alone.
                    if let Some(previous) = progress.applied.deferred.last_mut() {
                        previous.pending_candidate = None;
                    }
                    progress.applied.deferred.push(DeferredReport {
                        hold_commit: candidate.to_owned(),
                        held: merge.held.iter().copied().collect(),
                        pending_candidate: Some(candidate.to_owned()),
                        attempts: Vec::new(),
                    });
                    progress.deferred_merge = Some(merge);
                    #[cfg(test)]
                    if let Some(hook) = super::task_sync_conflict::AFTER_DEFERRED_MERGE.take() {
                        hook().map_err(MergeDryRunFailure::HoldOnly)?;
                    }
                }
                if include_memories
                    && !receipt.memory_partial
                    && let Some(oid) = candidate_memories_oid
                {
                    *verified_memory_tree = Some((oid, memory_bytes));
                }
                let unapplied_tasks = receipt
                    .result
                    .tasks
                    .into_iter()
                    .filter(|task| task.status != TaskSyncTaskStatus::Applied)
                    .collect::<Vec<_>>();
                Ok(unapplied_tasks)
            }
            Err(err) => Err(
                if direct_failure
                    || err.is::<ActiveRunHold>()
                    || is_local_merge_contention_error(&err)
                    || check_ref_at(repo, sync_ref, expected_ref_tip).is_err()
                {
                    MergeDryRunFailure::HoldOnly(err)
                } else {
                    MergeDryRunFailure::Other(err)
                },
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn merge_sync_ref(
        &self,
        code_checkout: &Path,
        common_git_dir: &Path,
        options: &FolderSyncOptions<'_>,
        sync_ref: &str,
        sync_tip: &mut String,
        incoming: &str,
        local_basis: &directory::FolderBasis,
        local_memories: bool,
        merge_basis: MergeBasis<'_>,
        progress: &mut SyncProgress<impl Fn(&ImportOutcome)>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Option<(bool, Vec<TaskSyncTaskResult>)>> {
        let mut comparisons = comparisons;
        if let MergeBasis::Pending(head, omitted, released) = merge_basis
            && !released.is_empty()
        {
            let opening = progress.opening.clone();
            let tip = sync_tip.as_str();
            let outcome = Box::pin(reconcile_released_planning(
                code_checkout,
                common_git_dir,
                options,
                tip,
                incoming,
                local_basis,
                &opening,
                released,
                omitted,
                |candidate, admission, resolutions| {
                    if admission.memories()
                        && !matches!(admission, MergeAdmission::FromTip { source, .. } if source != tip)
                    {
                        self.require_sync_merge_memory_publication(
                            code_checkout,
                            tip,
                            incoming,
                            candidate,
                        )
                        .map_err(classify_merge_admission_error)?;
                    }
                    progress.resolving = resolutions;
                    self.admit_and_publish_merge_commit(
                        code_checkout,
                        sync_ref,
                        tip,
                        candidate,
                        admission,
                        Some(head),
                        progress,
                        None,
                        None,
                        comparisons.as_deref_mut(),
                        verified_memory_tree,
                    )
                },
            ))
            .await?;
            if let Some((candidate, memories, held)) = outcome {
                *sync_tip = candidate;
                return Ok(Some((memories, held)));
            }
        }
        if sync_tip == incoming {
            return Ok(None);
        }
        check_commit_in(code_checkout, incoming)?;
        let bases = all_merge_bases(code_checkout, sync_tip, incoming).await?;
        let base = bases
            .first()
            .context("Git merge-base returned no common data history")?
            .clone();
        if base == incoming {
            ensure!(
                local_memories
                    || !directory::committed_folder_basis_in(code_checkout, incoming)?
                        .is_some_and(|basis| basis.memory_capable),
                DROPPED_MEMORY_PROFILE
            );
            return Ok(None);
        }
        let incoming_memories =
            check_merge_profiles(code_checkout, local_basis, local_memories, incoming, &bases)?
                .memory_capable;
        if base == *sync_tip {
            let unchanged =
                merge_basis.unchanged_holds(code_checkout, sync_tip.as_str(), incoming)?;
            let admission = self.admit_and_publish_fast_forward_commit(
                code_checkout,
                sync_ref,
                sync_tip.as_str(),
                incoming,
                local_basis.profile.include_notes,
                local_memories,
                merge_basis,
                progress,
                unchanged.as_ref(),
                comparisons,
                verified_memory_tree,
            );
            let imported_held = match admission {
                Ok(held) => held,
                Err(error) => {
                    // A saved publication intent keeps strict mode active
                    // even when the retry omits --require-full-apply.
                    let Some(refusal) =
                        error.downcast_ref::<CompletionImportRefusal>().filter(|_| {
                            progress.guard.is_none()
                                && matches!(merge_basis, MergeBasis::Ordinary { .. })
                        })
                    else {
                        return Err(error);
                    };
                    // The import rolled back. Keep the actual ancestor and
                    // descendant as operands, including when the user later
                    // selects an exact copy of the incoming tree.
                    let id = refusal.task;
                    let tasks = fast_forward_inputs(
                        code_checkout,
                        &self.project_id,
                        sync_tip,
                        incoming,
                        id,
                    )?;
                    let Some(pair) = tasks.first().and_then(|row| row.parent_text(id)) else {
                        return Err(error);
                    };
                    if !super::task_sync_completion::competing_completions(pair)? {
                        return Err(error);
                    }
                    if let Err(version) = require_sync_git_version(code_checkout).await {
                        if version.is::<OldSyncGit>() {
                            return Err(error.context(ChoiceGitVersion));
                        }
                        return Err(version);
                    }
                    let shallow = read_repo_shallow_bytes(common_git_dir)?;
                    let opened = Box::pin(open_isolated_conflict(
                        code_checkout,
                        common_git_dir,
                        &self.project_id,
                        options,
                        sync_ref,
                        sync_tip,
                        sync_tip,
                        None,
                        incoming,
                        local_basis.profile.include_notes,
                        local_memories || incoming_memories,
                        tasks.iter().map(git::GitTaskConflict::path).collect(),
                        Some(sync_tip),
                        Some(ConflictValidation {
                            error: &error,
                            tasks: &tasks,
                            resolved_envelope_tree: None,
                        }),
                        &progress.opening,
                        shallow.as_deref(),
                    ))
                    .await?;
                    return Err(FolderGitConflict {
                        state: opened.state,
                        prior_imports: CommittedSyncImports::default(),
                        tasks,
                        validation_detail: Some(format!("{error:#}")),
                    }
                    .into());
                }
            };
            incoming.clone_into(sync_tip);
            return Ok(Some((incoming_memories, imported_held)));
        }

        let opening = progress.opening.clone();
        // A strict obligation can outlive its command-line flag. Keep legacy
        // previews and conflict recovery on their existing admission paths.
        let can_defer = progress.guard.is_none()
            && progress.preview.is_none()
            && !options.no_push
            && options.conflict_action == SyncConflictAction::None
            && matches!(
                merge_basis,
                MergeBasis::Ordinary {
                    held: [],
                    recovering_conflict: false
                }
            );
        let recorded = if progress.guard.is_none()
            && progress.preview.is_none()
            && !local_memories
            && !incoming_memories
            && matches!(merge_basis, MergeBasis::Ordinary { held: [], .. })
        {
            self.task_sync_folder_head(&local_basis.profile, Utc::now())
                .ok()
                .flatten()
                .filter(|(_, head)| head.pending.is_empty() && head.unexported.is_empty())
                .and_then(|(id, head)| {
                    head.import_basis()
                        .filter(|source| source.commit == *sync_tip)
                        .map(|source| (id, source))
                })
        } else {
            None
        };
        let imported_held = merge_divergent_ref(
            code_checkout,
            common_git_dir,
            options,
            sync_ref,
            sync_tip,
            incoming,
            local_basis,
            local_memories,
            incoming_memories,
            merge_basis,
            recorded.as_ref().map(|(_, source)| source),
            progress.preview.take(),
            &opening,
            &|local_parent, incoming_parent, candidate| {
                self.require_sync_merge_memory_publication(
                    code_checkout,
                    local_parent,
                    incoming_parent,
                    candidate,
                )
            },
            &mut |expected_tip, candidate, include_memories, incremental| {
                let unchanged = merge_basis
                    .unchanged_holds(code_checkout, expected_tip, candidate)
                    .map_err(MergeDryRunFailure::Other)?;
                let (admission, expected_head) = if incremental {
                    (
                        MergeAdmission::FromTip {
                            source: expected_tip,
                            basis: local_basis,
                        },
                        recorded.as_ref().map(|(id, _)| id),
                    )
                } else {
                    (
                        MergeAdmission::Full {
                            memories: include_memories,
                        },
                        merge_basis.expected_head(),
                    )
                };
                let fresh = can_defer.then_some(FreshMerge {
                    incoming,
                    local: expected_tip,
                });
                self.admit_and_publish_merge_commit(
                    code_checkout,
                    sync_ref,
                    expected_tip,
                    candidate,
                    admission,
                    expected_head,
                    progress,
                    unchanged.as_ref(),
                    fresh.as_ref(),
                    comparisons.as_deref_mut(),
                    verified_memory_tree,
                )
            },
        )
        .await?;
        Ok(Some((local_memories || incoming_memories, imported_held)))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct LegacyPlanningConflict(String);

// A locally edited neighbour or a released overlap may need the confirmed
// basis to show both sides. Never retry a live claim or a memory refusal.
fn admit_legacy_outcome(outcome: &crate::storage::FolderDeltaOutcome) -> Result<()> {
    let rejected: Vec<_> = outcome
        .result
        .tasks
        .iter()
        .filter(|task| {
            task.status != TaskSyncTaskStatus::Applied && !task_hold_admitted(task, None)
        })
        .collect();
    if !memory_refused(&outcome.memories) && rejected.is_empty() {
        return Ok(());
    }
    if !memory_refused(&outcome.memories)
        && let Some(task) = rejected
            .iter()
            .find(|row| row.reason.as_deref() == Some("active_run"))
    {
        return Err(
            anyhow::Error::new(TaskSyncRefusal::ActiveRun.invalid(format!(
                "the checkout import was rolled back. {}",
                task.detail.as_deref().unwrap_or_default()
            )))
            .context(ActiveRunHold::Held(task.task.0)),
        );
    }
    let graph = !memory_refused(&outcome.memories)
        && rejected.iter().all(|task| {
            task.status == TaskSyncTaskStatus::Refused
                && matches!(
                    task.reason.as_deref(),
                    Some("retained_graph" | "retained_reference")
                )
        });
    // Every released overlap corresponds to one rejected planning row.
    let released = !memory_refused(&outcome.memories) && outcome.released.len() == rejected.len();
    let reason = first_outcome_unapplied_reason(&outcome.memories, rejected);
    if graph || released {
        return Err(LegacyPlanningConflict(reason.to_string()).into());
    }
    bail!("{reason}")
}

fn is_local_merge_contention_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let Some(store_err) = cause.downcast_ref::<crate::storage::StoreError>() else {
            return false;
        };
        crate::storage::is_transient_busy_error(store_err)
            || crate::storage::is_local_planning_freshness_refusal(store_err)
            || matches!(
                store_err,
                crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::BaselineHeadMoved
                        | TaskSyncRefusal::FolderBusy
                        | TaskSyncRefusal::FeedProjectionGap
                        | TaskSyncRefusal::IncrementalBasisUnavailable,
                    ..
                } | crate::storage::StoreError::WorkWriterAdmissionRefused { .. }
                    | crate::storage::StoreError::ControlRequestExpired
                    | crate::storage::StoreError::StoreFileIo { .. }
                    | crate::storage::StoreError::Sqlite(_)
                    | crate::storage::StoreError::SqliteFile { .. }
            )
    })
}

fn has_unapplied_changes(
    held: &[TaskSyncTaskResult],
    tasks: &[WithheldTask],
    memories: &[WithheldKey],
) -> bool {
    !held.is_empty() || !tasks.is_empty() || !memories.is_empty()
}

fn changed_held_planning(task: &TaskSyncTaskResult) -> bool {
    task.status == TaskSyncTaskStatus::Held
        && task.reason.as_deref() == Some("local_planning_changed")
}

// A deferred key follows its task hold. It keeps memory_partial true so
// the next candidate reads the tree again even if no memory files changed.
pub(super) fn memory_refused(memories: &[KeyImportResult]) -> bool {
    memories.iter().any(|row| {
        matches!(
            row,
            KeyImportResult::Refused { .. } | KeyImportResult::ConcurrentRetirement { .. }
        )
    })
}

// These imports committed before the caller decided to stop. Keep the
// applied subset distinct from a rejected pre-CAS candidate (rolled back).
fn report_committed_import(
    receipt: super::FolderImportReceipt,
    confirming_holds: Option<&BTreeSet<WorkId>>,
    allow_changed: bool,
) -> Result<Vec<TaskSyncTaskResult>> {
    let mut tasks = receipt.result.tasks;
    let task_results = tasks.len();
    tasks.retain(|task| task.status != TaskSyncTaskStatus::Applied);
    if !memory_refused(&receipt.memories)
        && tasks.iter().all(|task| {
            task_hold_admitted(task, confirming_holds)
                || (allow_changed && changed_held_planning(task))
        })
    {
        return Ok(tasks);
    }
    let refusal = refuse_unapplied(&receipt.memories, receipt.memory_partial, &tasks);
    if !receipt.memory_partial {
        return refusal;
    }

    let applied_tasks = if receipt.result.changed {
        task_results - tasks.len()
    } else {
        0
    };
    let changed_memory_keys = receipt
        .memories
        .iter()
        .filter(|result| {
            matches!(
                result,
                KeyImportResult::Applied { outcome, .. }
                    if outcome.appended_revisions > 0 || outcome.retired
            )
        })
        .count();
    let incoming = receipt
        .incoming_memory_commit
        .as_deref()
        .unwrap_or("unknown");
    refusal.with_context(|| {
        format!(
            "Incoming memory commit: {incoming}. This import committed changes to {applied_tasks} tasks and {changed_memory_keys} memory keys. Remote publication status is not established by this import."
        )
    })
}

fn refuse_unapplied<T>(
    memories: &[KeyImportResult],
    memory_partial: bool,
    tasks: &[TaskSyncTaskResult],
) -> Result<T> {
    let mut memory_issues = String::new();
    for result in memories {
        let (key, reason) = match result {
            KeyImportResult::Applied { .. } => continue,
            KeyImportResult::Deferred { key, target } => {
                writeln!(
                    memory_issues,
                    "{} (waiting for task {})",
                    super::terminal_error_line(key),
                    target.0
                )?;
                continue;
            }
            KeyImportResult::Refused { key, reason } => (key, reason),
            KeyImportResult::ConcurrentRetirement { key, remedy, .. } => (key, remedy),
        };
        writeln!(
            memory_issues,
            "{} ({})",
            super::terminal_error_line(key),
            super::terminal_error_line(reason)
        )?;
    }
    let mut task_issues = String::new();
    for task in tasks {
        let status = match task.status {
            TaskSyncTaskStatus::Applied => continue,
            TaskSyncTaskStatus::Held => "held",
            TaskSyncTaskStatus::Refused => "refused",
        };
        write!(
            task_issues,
            "{} {status} ({})",
            task.task.0,
            task.reason.as_deref().unwrap_or("reason unavailable")
        )?;
        if let Some(detail) = &task.detail {
            write!(task_issues, " {}", super::terminal_error_line(detail))?;
        }
        task_issues.push('\n');
    }
    let mut unapplied = String::new();
    if memory_partial {
        write!(
            unapplied,
            "the data import did not apply these memories:\n{memory_issues}"
        )?;
    }
    if !task_issues.is_empty() {
        write!(
            unapplied,
            "the data import did not apply these tasks:\n{task_issues}"
        )?;
    }
    bail!(
        "{unapplied}Resolve the listed issues. Rerun your original sync \
         invocation with all its options, including any `--no-push` and `--remote`."
    )
}

fn classify_merge_admission_error(err: anyhow::Error) -> MergeDryRunFailure {
    if is_local_merge_contention_error(&err) {
        MergeDryRunFailure::HoldOnly(err)
    } else {
        MergeDryRunFailure::Other(err)
    }
}

#[derive(Clone, Copy)]
enum MergeAdmission<'a> {
    Full {
        memories: bool,
    },
    // The released edits are based on the confirmed tip or a fetched
    // descendant. The importer verifies the complete delta from the tip.
    FromTip {
        source: &'a str,
        basis: &'a directory::FolderBasis,
    },
}

impl MergeAdmission<'_> {
    fn memories(self) -> bool {
        match self {
            Self::Full { memories } => memories,
            Self::FromTip { basis, .. } => basis.memory_capable,
        }
    }
}

enum MergeDryRunFailure {
    HoldOnly(anyhow::Error),
    Other(anyhow::Error),
}

/// The same validated merge tree must serve both decisions. A path absent
/// from the delta against the peer will publish exactly the peer's bytes.
struct FreshMerge<'a> {
    incoming: &'a str,
    local: &'a str,
}

impl FreshMerge<'_> {
    fn admit(
        &self,
        repo: &Path,
        candidate: &str,
        rejected: &[&TaskSyncTaskResult],
        outcome: &crate::storage::FolderDeltaOutcome,
    ) -> Result<Option<DeferredMerge>> {
        if rejected
            .iter()
            .any(|row| row.status != TaskSyncTaskStatus::Held)
        {
            return Ok(None);
        }
        let imported = &outcome.head;
        let mut held = BTreeSet::new();
        for row in rejected {
            if row.reason.as_deref() == Some("active_run") {
                check_direct_hold(outcome, row.task, None)?;
                held.insert(row.task);
            }
        }
        if held.is_empty() {
            return Ok(None);
        }
        let outgoing = task_changes(repo, self.incoming, candidate)?;
        check_held_overlap(&held, &outgoing)?;
        let merge = DeferredMerge {
            candidate: candidate.to_owned(),
            incoming: self.incoming.to_owned(),
            required_children: outcome.required_children.clone(),
            retained_links: task_links_at(
                repo,
                &imported.project_id,
                self.local,
                held.iter().copied(),
            )?,
            claims: outcome
                .direct_run_holds
                .iter()
                .filter_map(|(&id, claim)| claim.clone().map(|claim| (id, claim)))
                .collect(),
            held,
        };
        // An outgoing child can itself be held by its ancestor. Diagnose
        // that link before refusing mixed holds, regardless of row order.
        merge.check_links(repo, &imported.project_id, &outgoing)?;
        Ok((merge.held.len() == rejected.len()).then_some(merge))
    }
}

fn check_direct_hold(
    outcome: &crate::storage::FolderDeltaOutcome,
    id: WorkId,
    previous: Option<&crate::storage::HeldClaim>,
) -> Result<()> {
    // The project feed includes renewals. Only a confirmation has a
    // previously admitted claim to compare against. Leave export debt intact.
    let direct = outcome.direct_run_holds.get(&id);
    if outcome.head.unexported.contains(&id)
        && !direct
            .and_then(Option::as_ref)
            .zip(previous)
            .is_some_and(|(current, original)| current.renews(original))
    {
        return Err(blocked_by_active_run(
            id,
            "Unexported local activity overlaps the peer edit",
        ));
    }
    if direct.is_none() {
        return Err(blocked_by_active_run(
            id,
            "Only unchanged holds by the edited task's own run can be deferred",
        ));
    }
    if !matches!(outcome.head.pending.get(&id), Some(Some(_))) {
        return Err(blocked_by_active_run(
            id,
            "No pending peer document to retain",
        ));
    }
    Ok(())
}

fn check_held_overlap(held: &BTreeSet<WorkId>, outgoing: &BTreeSet<WorkId>) -> Result<()> {
    if let Some(id) = held.intersection(outgoing).next() {
        return Err(blocked_by_active_run(
            *id,
            "Outgoing changes overlap the peer edit on this task",
        ));
    }
    Ok(())
}

fn task_changes(repo: &Path, before: &str, after: &str) -> Result<BTreeSet<WorkId>> {
    changed_task_paths(repo, before, after)?
        .iter()
        .map(|path| git::task_path(path))
        .collect()
}

#[derive(Default)]
struct EndpointLinks {
    forward: TaskLinks,
    required_children: Vec<(WorkId, WorkId)>,
}

fn task_links_at(
    repo: &Path,
    project: &crate::ProjectId,
    commit: &str,
    ids: impl IntoIterator<Item = WorkId>,
) -> Result<EndpointLinks> {
    let documents = git::read_tasks_at(repo, project, commit, ids, crate::operation_time::MINIMUM)?;
    let mut links = EndpointLinks::default();
    for (id, document) in documents {
        let Some(task) = document else { continue };
        if task.child_requirement == crate::ChildRequirement::Required
            && let Some(parent) = task.parent_id
        {
            links.required_children.push((parent, id));
        }
        links.forward.insert(id, git::task_links(&task));
    }
    Ok(links)
}

// Keep only the admitted graph, never task text. A follow-up export or a
// retry can change the commit that will actually be sent to the peer.
struct DeferredMerge {
    candidate: String,
    incoming: String,
    held: BTreeSet<WorkId>,
    claims: std::collections::BTreeMap<WorkId, crate::storage::HeldClaim>,
    retained_links: EndpointLinks,
    required_children: Vec<(WorkId, WorkId)>,
}

// A retry can apply some or all pending tasks. Keep the original receipt
// and push attempts even when the admission graph is no longer needed.
#[derive(Debug)]
struct DeferredReport {
    hold_commit: String,
    held: Vec<WorkId>,
    pending_candidate: Option<String>,
    attempts: Vec<DeferredPush>,
}

#[derive(Debug)]
struct DeferredPush {
    commit: String,
    publication: &'static str,
}

impl fmt::Display for DeferredReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "local import at {} deferred task edits. earlier_held_tasks={}",
            self.hold_commit,
            self.held.len()
        )?;
        for id in &self.held {
            write!(formatter, " held_task={} reason=active_run", id.0)?;
        }
        for attempt in &self.attempts {
            write!(
                formatter,
                " attempted_commit={} publication={}",
                attempt.commit, attempt.publication
            )?;
        }
        if let Some(commit) = &self.pending_candidate {
            write!(formatter, " candidate_commit={commit} publication=blocked")?;
        }
        Ok(())
    }
}

impl DeferredMerge {
    fn recheck(
        &mut self,
        repo: &Path,
        project: &crate::ProjectId,
        incoming: Option<&str>,
        tip: &str,
    ) -> Result<()> {
        let peer = incoming.context("peer branch disappeared while a task edit was pending")?;
        if self.candidate == tip && self.incoming == peer {
            return Ok(());
        }
        let outgoing = task_changes(repo, peer, tip)?;
        check_held_overlap(&self.held, &outgoing)?;
        tip.clone_into(&mut self.candidate);
        peer.clone_into(&mut self.incoming);
        self.check_links(repo, project, &outgoing)
    }

    fn check_links(
        &self,
        repo: &Path,
        project: &crate::ProjectId,
        outgoing: &BTreeSet<WorkId>,
    ) -> Result<()> {
        // Incremental admission has no decoded snapshot. Read both sets
        // of endpoints, including any outgoing removals.
        let roots = self.held.union(outgoing).copied();
        let links = task_links_at(repo, project, &self.candidate, roots)?;
        // A held removal has no peer document to retain.
        if let Some(id) = self.held.iter().find(|id| !links.forward.contains_key(id)) {
            return Err(blocked_by_active_run(
                *id,
                "No pending peer document to retain",
            ));
        }
        if outgoing.is_empty() {
            return Ok(());
        }
        // A removed link is itself a graph change. Check the peer's old
        // outgoing rows and the local rows the importer leaves in place.
        let previous = task_links_at(repo, project, &self.incoming, outgoing.iter().copied())?;
        // Completion edges run from parent to child. For an unchanged
        // child use the importer's validated overlay. For an endpoint use
        // the exact Git documents, including any removed requirement.
        let mut search = LinkSearch::new(&self.held, outgoing);
        for &(parent, child) in self
            .required_children
            .iter()
            .filter(|(_, child)| !self.held.contains(child) && !outgoing.contains(child))
            .chain(&links.required_children)
            .chain(&previous.required_children)
            .chain(
                self.retained_links
                    .required_children
                    .iter()
                    .filter(|(_, child)| self.held.contains(child)),
            )
        {
            search
                .completion
                .entry(parent)
                .or_default()
                .push(("required child", child));
        }
        // Check both sets of endpoints before opening the intermediate
        // reader. A direct refusal must not depend on unrelated branches.
        for (starts, before) in [(outgoing, &previous), (&self.held, &self.retained_links)] {
            for &id in starts {
                let edges = links
                    .forward
                    .get(&id)
                    .into_iter()
                    .chain(before.forward.get(&id))
                    .flatten();
                search.follow(id, id, edges)?;
            }
        }
        if search.queue.is_empty() {
            return Ok(());
        }
        git::with_task_links(repo, project, &self.candidate, move |read| {
            search.finish(read)
        })
    }
}

// Search from both sets of endpoints in breadth-first order. Reaching a
// common ancestor alone proves no dependency, so keep visited sets separate.
struct LinkSearch {
    completion: TaskLinks,
    held: BTreeSet<WorkId>,
    outgoing: BTreeSet<WorkId>,
    from_held: BTreeSet<WorkId>,
    from_outgoing: BTreeSet<WorkId>,
    queue: std::collections::VecDeque<(WorkId, WorkId)>,
}

impl LinkSearch {
    fn new(held: &BTreeSet<WorkId>, outgoing: &BTreeSet<WorkId>) -> Self {
        Self {
            completion: TaskLinks::new(),
            held: held.clone(),
            outgoing: outgoing.clone(),
            from_held: held.clone(),
            from_outgoing: outgoing.clone(),
            queue: std::collections::VecDeque::new(),
        }
    }

    fn follow<'a>(
        &mut self,
        start: WorkId,
        owner: WorkId,
        edges: impl IntoIterator<Item = &'a TaskLink>,
    ) -> Result<()> {
        let (ends, visited) = if self.held.contains(&start) {
            (&self.outgoing, &mut self.from_held)
        } else {
            (&self.held, &mut self.from_outgoing)
        };
        let children = self.completion.get(&owner).into_iter().flatten();
        for (relation, target) in edges.into_iter().copied().chain(children.copied()) {
            if ends.contains(&target) {
                let link = LinkedHold {
                    start: start.0,
                    owner: owner.0,
                    relation,
                    target: target.0,
                };
                return Err(anyhow::Error::new(
                    TaskSyncRefusal::ActiveRun.invalid("merge blocked before publication"),
                )
                .context(link));
            }
            if visited.insert(target) {
                self.queue.push_back((start, target));
            }
        }
        Ok(())
    }

    fn finish(&mut self, read: &mut dyn FnMut(WorkId) -> Result<Vec<TaskLink>>) -> Result<()> {
        let mut links = TaskLinks::new();
        while let Some((start, owner)) = self.queue.pop_front() {
            let edges = match links.entry(owner) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(read(owner)?),
            };
            self.follow(start, owner, edges.iter())?;
        }
        Ok(())
    }
}

/// The committed reader proves a pending selection against Git history.
/// A confirming import also checks that other holds were already allowed
/// for these paths. Only ordinary divergent publication checks new holds
/// separately against the validated merge tree.
pub(super) fn task_hold_admitted(
    task: &TaskSyncTaskResult,
    confirming_holds: Option<&BTreeSet<WorkId>>,
) -> bool {
    task.status == TaskSyncTaskStatus::Held
        && match (confirming_holds, task.reason.as_deref()) {
            (_, Some("selected_planning_pending")) | (None, Some("local_planning_unpublished")) => {
                true
            }
            (Some(allowed), Some("local_planning_unpublished" | "active_run")) => {
                allowed.contains(&task.task)
            }
            _ => false,
        }
}

enum UnappliedOutcomeReason<'a> {
    Memory(String),
    Task(&'a TaskSyncTaskResult),
    Unknown,
}

impl fmt::Display for UnappliedOutcomeReason<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(reason) => formatter.write_str(reason),
            Self::Task(task) => match (task.reason.as_deref(), task.detail.as_deref()) {
                (Some(reason), Some(detail)) => write!(formatter, "{reason}: {detail}"),
                (Some(text), None) | (None, Some(text)) => formatter.write_str(text),
                (None, None) => formatter.write_str("invalid task or memory state"),
            },
            Self::Unknown => formatter.write_str("invalid task or memory state"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CompletionImportStage {
    Merge,
    Resolution,
    FastForward,
}

impl fmt::Display for CompletionImportStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Merge => "merge_import_admission",
            Self::Resolution => "resolution_import_admission",
            Self::FastForward => "fast_forward_import_admission",
        })
    }
}

/// A completion change refused before the candidate import and ref advance.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("task {} refused during {stage}: unsupported_fields (completion)", .task.0)]
pub struct CompletionImportRefusal {
    pub task: WorkId,
    pub stage: CompletionImportStage,
    pub other_unapplied_tasks: usize,
}

impl CompletionImportRefusal {
    /// Only the typed upgrade advice is safe to append to a short refusal.
    #[must_use]
    pub fn git_upgrade_hint(error: &anyhow::Error) -> Option<String> {
        error
            .downcast_ref::<ChoiceGitVersion>()
            .map(ToString::to_string)
    }
}

fn completion_admission_error(
    stage: CompletionImportStage,
    rejected: &[&TaskSyncTaskResult],
    tasks: &[TaskSyncTaskResult],
    message: String,
) -> anyhow::Error {
    // The general failure can lead with a memory or an unrelated task.
    // Select the UUID and completion code together from a blocking row.
    let refused = rejected.iter().find(|task| {
        task.status == TaskSyncTaskStatus::Refused
            && task.reason.as_deref() == Some("unsupported_fields")
            && task.detail.as_deref().is_some_and(|fields| {
                fields
                    .split(',')
                    .any(|field| field.trim() == TaskField::Completion.as_str())
            })
    });
    let Some(refused) = refused else {
        return anyhow::Error::msg(message);
    };
    let other_unapplied_tasks = tasks
        .iter()
        .filter(|task| task.task != refused.task && task.status != TaskSyncTaskStatus::Applied)
        .count();
    anyhow::Error::new(CompletionImportRefusal {
        task: refused.task,
        stage,
        other_unapplied_tasks,
    })
    .context(message)
}

fn first_outcome_unapplied_reason<'a>(
    memories: &[KeyImportResult],
    rejected_tasks: impl IntoIterator<Item = &'a TaskSyncTaskResult>,
) -> UnappliedOutcomeReason<'a> {
    let first_memory = memories.iter().find_map(|result| match result {
        KeyImportResult::Applied { .. } | KeyImportResult::Deferred { .. } => None,
        KeyImportResult::Refused { key, reason } => Some(format!("memory `{key}`: {reason}")),
        KeyImportResult::ConcurrentRetirement { key, remedy, .. } => {
            Some(format!("memory `{key}`: {remedy}"))
        }
    });
    first_memory
        .map(UnappliedOutcomeReason::Memory)
        .or_else(|| {
            rejected_tasks
                .into_iter()
                .next()
                .map(UnappliedOutcomeReason::Task)
        })
        .unwrap_or(UnappliedOutcomeReason::Unknown)
}

impl SyncConflictState {
    // A fast-forward is the only real-parent comparison whose recorded
    // validation base is the local parent itself. Exclude scratch operands.
    pub(super) fn fast_forward_refusal(&self) -> bool {
        self.refused_completion().is_some()
            && self.comparison.as_ref().is_some_and(|c| {
                c.omitted.is_empty() && c.validation_base.as_ref() == Some(&self.local_parent)
            })
    }

    // A clean merge has no Git stages for a one-sided completion change.
    // Only the task identified by the import refusal is a decision. Never
    // promote graph neighbours, omitted restorations or synthetic holds.
    pub(super) fn refused_completion(&self) -> Option<WorkId> {
        let comparison = self.comparison.as_ref()?;
        let id = comparison.unsupported_completion_task?;
        (comparison.validation_base.is_some()
            && self.opening.held.is_none()
            && self.initial_task_changes.is_some()
            && self.local_parent != self.incoming_parent
            && !comparison.omitted.contains(&id))
        .then_some(id)
    }
}

// Only an unmerged path in the original Git comparison represents two
// published inputs. A mixed editor also stages SQLite overlaps against
// a synthetic base, and graph validation displays rows for context.
pub(super) fn is_git_conflict(state: &SyncConflictState, id: WorkId) -> bool {
    let Some(comparison) = &state.comparison else {
        return false;
    };
    if state.initial_task_changes.is_none() || state.local_parent == state.incoming_parent {
        return false;
    }
    match &state.opening.held {
        Some(held) => held.private.as_ref().is_some_and(|private| {
            private.validation_base.is_none() && !private.held_tasks.contains(&id)
        }),
        None => comparison.validation_base.is_none() && !comparison.omitted.contains(&id),
    }
}

// A decision can match either parent byte-for-byte. Carry the actual
// conflicting IDs into both freshness checks. Independent edits carried
// through by Git are governed by the ordinary importer and hold rules.
pub(super) fn conflict_task_ids(
    repo: &Path,
    state: &SyncConflictState,
) -> Result<BTreeSet<WorkId>> {
    let mut ids = state.additional_task_conflicts.clone().unwrap_or_default();
    // Earlier validation comparisons persisted the exact refusal but
    // omitted one-sided edits from the sampled and overflow paths.
    ids.extend(state.refused_completion());
    if state.initial_task_changes.is_none() {
        // Older records cannot distinguish an automatic merge from a choice
        // matching a parent. Recheck all differing tasks conservatively.
        return changed_task_paths(repo, &state.local_parent, &state.incoming_parent)?
            .iter()
            .map(|path| git::task_path(path))
            .collect();
    }
    for path in &state.conflicted_paths {
        if path.starts_with(".engram/tasks/") {
            ids.insert(git::task_path(path)?);
        }
    }
    Ok(ids)
}

fn resolution_proof_project(project_id: &crate::ProjectId, include_notes: bool) -> ProjectDocument {
    ProjectDocument {
        format: crate::task_sync::FORMAT.into(),
        project_id: project_id.clone(),
        notes_included: include_notes,
    }
}

pub(super) async fn resolution_title_exclusions(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    candidate: &str,
) -> Result<BTreeSet<WorkId>> {
    let mut excluded = changed_task_paths(repo, state.import_parent(), candidate)?
        .iter()
        .map(|path| git::task_path(path))
        .collect::<Result<BTreeSet<_>>>()?;
    let decisions = conflict_task_ids(repo, state)?;
    excluded.extend(&decisions);
    if let Some(initial) = &state.initial_task_changes {
        // Choosing the local parent can erase the whole candidate delta
        // while still rejecting the staged peer change.
        excluded.extend(&initial.from_local);
    }
    let Some(comparison) = &state.comparison else {
        return Ok(excluded);
    };
    if excluded.is_empty() || state.initial_task_changes.is_none() {
        return Ok(excluded);
    }
    if state.opening.held.is_none()
        && comparison.validation_base.is_some()
        && comparison.shallow.is_none()
        && !comparison.recorded_history
    {
        // Older validation records did not retain evidence of the original
        // history boundary. Keep ordinary admission and its active-run holds.
        return Ok(excluded);
    }

    if let Some(held) = &state.opening.held {
        // The writer has a separate proof for these pending operands.
        let held_tasks = held
            .private
            .as_ref()
            .map_or(&decisions, |private| &private.held_tasks);
        excluded.retain(|id| !held_tasks.contains(id));
    }
    if excluded.is_empty() {
        return Ok(excluded);
    }
    let stages: BTreeSet<_> = excluded
        .iter()
        .copied()
        .filter(|&task| decisions.contains(&task) && is_git_conflict(state, task))
        .collect();
    let other = excluded.difference(&stages).copied().collect();
    let project = resolution_proof_project(&state.project_id, state.include_notes);
    let (original, mut bases) =
        resolution_merge_tasks(repo, common, state, &project, comparison, &stages, &other).await?;
    let chosen = git::read_tasks_at(
        repo,
        &state.project_id,
        candidate,
        excluded.iter().copied(),
        crate::operation_time::MINIMUM,
    )?;
    for (id, stage) in original.stages {
        if let Some(document) = &chosen[&id]
            && stage.permits_title_choice(&project, document)
        {
            excluded.remove(&id);
        }
    }
    // Untouched automatic results use ordinary incoming admission.
    for (id, automatic) in original.automatic {
        let unchanged = match (automatic.as_ref(), chosen[&id].as_ref()) {
            (Some(a), Some(b)) => crate::task_sync::shared::governing_equal(a, b),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            excluded.remove(&id);
        }
    }

    let edited = excluded
        .difference(&stages)
        .copied()
        .collect::<BTreeSet<_>>();
    if !edited.is_empty() {
        if bases.is_empty()
            && state
                .opening
                .held
                .as_ref()
                .and_then(|held| held.private.as_ref())
                .is_some_and(|private| private.validation_base.is_none())
        {
            bases = completion_bases(common, state).await?;
        }
        let allowed = title_only_resolution_parents(
            repo, state, &project, comparison, bases, &chosen, edited,
        )?;
        excluded.retain(|id| !allowed.contains(id));
    }
    Ok(excluded)
}

async fn resolution_merge_tasks(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    project: &ProjectDocument,
    comparison: &super::task_sync_conflict::ConflictComparison,
    stages: &BTreeSet<WorkId>,
    automatic: &BTreeSet<WorkId>,
) -> Result<(git::ResolutionMergeTasks, Vec<String>)> {
    let local = state.local_parent.as_str();
    if let Some(held) = &state.opening.held {
        let mut result = git::ResolutionMergeTasks::default();
        let mut bases = Vec::new();
        if let Some(private) = &held.private
            && !stages.is_empty()
        {
            (result, bases) = replay_resolution_tasks(
                repo,
                common,
                state,
                project,
                private.operand.as_deref().unwrap_or(local),
                private.shallow.as_deref(),
                (stages, &BTreeSet::new()),
            )
            .await?;
        }
        // Outside the pending operands and unmerged stages, the held
        // editor uses the exact combined source it already retained.
        result.read_automatic_at(repo, project, &held.incoming, automatic)?;
        return Ok((result, bases));
    }
    let scratch;
    let operand = if comparison.omitted.is_empty() {
        local
    } else {
        scratch = pending_operand(repo, common, local, &comparison.omitted).await?;
        scratch.as_str()
    };
    replay_resolution_tasks(
        repo,
        common,
        state,
        project,
        operand,
        comparison.shallow.as_deref(),
        (stages, automatic),
    )
    .await
}

async fn replay_resolution_tasks(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    project: &ProjectDocument,
    operand: &str,
    shallow: Option<&str>,
    selection: (&BTreeSet<WorkId>, &BTreeSet<WorkId>),
) -> Result<(git::ResolutionMergeTasks, Vec<String>)> {
    let merge = compute_data_merge(
        repo,
        common,
        &state.project_id,
        &state.branch,
        operand,
        &state.incoming_parent,
        MergeHistory::Resolution(shallow),
    )
    .await?;
    ensure!(
        matches!(merge.tree_result.status.code(), Some(0 | 1)),
        "could not reproduce the pinned task resolution inputs"
    );
    let rows = git::read_resolution_merge_tasks(
        repo,
        project,
        &merge.tree_result.stdout,
        selection.0,
        selection.1,
    )?;
    Ok((rows, merge.bases))
}

fn title_only_resolution_parents(
    repo: &Path,
    state: &SyncConflictState,
    project: &ProjectDocument,
    comparison: &super::task_sync_conflict::ConflictComparison,
    mut bases: Vec<String>,
    chosen: &BTreeMap<WorkId, Option<crate::task_sync::TaskDocument>>,
    mut ids: BTreeSet<WorkId>,
) -> Result<BTreeSet<WorkId>> {
    let validation_base = match &state.opening.held {
        Some(held) => held
            .private
            .as_ref()
            .and_then(|private| private.validation_base.as_ref()),
        None => comparison.validation_base.as_ref(),
    };
    if state.local_parent == state.incoming_parent {
        bases = vec![state.local_parent.clone()];
    } else if let Some(base) = validation_base {
        bases = vec![base.clone()];
    } else if bases.is_empty() {
        return Ok(BTreeSet::new());
    }
    let read = |commit, ids: &BTreeSet<WorkId>| {
        git::read_resolution_task_proof_at(repo, project, commit, ids, directory::MAX_TREE_BYTES)
    };
    let local = read(&state.local_parent, &ids)?;
    let peer = read(&state.incoming_parent, &ids)?;
    for base in &bases {
        let agreed = read(base, &ids)?;
        let mut title_only = BTreeSet::new();
        for &id in &ids {
            let (Some(Some(base)), Some(Some(local)), Some(Some(peer)), Some(chosen)) =
                (agreed.get(&id), local.get(&id), peer.get(&id), &chosen[&id])
            else {
                continue;
            };
            if same_open_planning_except_title(base, local)
                && same_open_planning_except_title(base, peer)
                && same_open_planning_except_title(base, chosen)
            {
                title_only.insert(id);
            }
        }
        ids = title_only;
        if ids.is_empty() {
            break;
        }
    }
    Ok(ids)
}

// An independent remote advance can be merged by the ordinary follow-up
// exchange. A competing edit needs a new comparison before local publication.
async fn check_resolution_tip(
    repo: &Path,
    common_git_dir: &Path,
    branch: &str,
    decisions: &BTreeSet<WorkId>,
    (local, incoming): (&str, &str),
    fetched: Option<&str>,
    candidate: &str,
) -> Result<Option<AdmittedMerge>> {
    let tip = fetched.context("the remote data branch was removed")?;
    if tip == incoming {
        return Ok(None);
    }
    ensure!(
        is_ancestor_in(repo, incoming, tip).await?,
        "remote data history changed from {incoming} to {tip}"
    );
    let advanced = changed_task_paths(repo, incoming, tip)?;
    if !advanced.is_empty() {
        // The first import starts at the local parent. A removal inherited
        // cleanly from incoming can be absent from incoming..candidate.
        // Refuse a restoration before SQLite can retire that ID, even if
        // the combined graph would be valid again after the second import.
        let removals = task_delta_paths(repo, local, candidate, "--diff-filter=D")?;
        if let Some(path) = advanced.intersection(&removals).next() {
            bail!(
                "remote advance to {tip} changed {} before its local retirement",
                super::terminal_error_line(path)
            );
        }
        // Choosing the incoming version is a decision too.
        let mut resolved = changed_task_paths(repo, incoming, candidate)?;
        resolved.extend(
            decisions
                .iter()
                .map(|id| format!(".engram/tasks/{}.json", id.0)),
        );
        if let Some(path) = advanced.intersection(&resolved).next() {
            bail!(
                "remote advanced from {incoming} to {tip} and changed {}",
                super::terminal_error_line(path)
            );
        }
    }
    // Even a byte-for-byte choice of the incoming tasks can retire
    // local IDs. Check the new tip before either initial import or replay.
    // The follow-up merge reuses this admission for the same tree.
    let (_, proof) = Box::pin(preview_sync_merge(
        repo,
        common_git_dir,
        branch,
        candidate,
        tip,
        PreviewPurpose::Resolution,
    ))
    .await?;
    Ok(Some(proof))
}

// The checkout is a merge parent, but its removals have not been
// imported. Keep the private ref at the last agreed SQLite basis until
// the agent's choice has passed both graph and freshness checks.
struct CheckoutPreview<'a> {
    service: &'a LocalWorkService,
    options: &'a FolderSyncOptions<'a>,
    base: &'a str,
    head: &'a crate::ObjectId,
    opening: &'a ConflictOpening,
}

impl CheckoutPreview<'_> {
    #[allow(clippy::too_many_arguments)]
    async fn open(
        &self,
        repo: &Path,
        common: &Path,
        checkout: &str,
        incoming: &str,
        tree: &str,
        merge: &DataMerge,
        validation: Option<anyhow::Error>,
    ) -> Result<FolderGitConflict> {
        let service = self.service;
        let branch = self.options.branch;
        let legacy_ref = format!("refs/heads/{branch}");
        let sync_ref = sync_ref_name(branch);
        let SyncEnrollment {
            basis,
            profile,
            recorded,
        } = service.validate_sync_enrollment_and_profile(
            repo,
            self.base,
            self.options.origin_machine,
        )?;
        ensure!(
            self.head == &recorded.head_id && is_ancestor_in(repo, self.base, checkout).await?,
            "the checkout no longer matches the confirmed SQLite basis. Retry sync"
        );
        let notes = profile.include_notes;
        let local = directory::committed_folder_basis_in(repo, checkout)?
            .context("missing legacy checkout envelope")?;
        ensure!(
            local.project_id == service.project_id && local.profile.include_notes == notes,
            "legacy checkout uses a different project or notes profile"
        );
        let peer_memories =
            admit_sync_candidate_commit(repo, &service.project_id, incoming, notes, false)?
                .memory_capable;
        let memories = local.memory_capable || peer_memories || basis.memory_capable;
        admit_tree_structure_and_bounds_in(repo, tree, true)?;
        let (paths, tasks) = if validation.is_some() {
            let paths = changed_task_paths(repo, checkout, incoming)?;
            let tasks = git::GitTaskConflict::validation_inputs(
                repo,
                &service.project_id,
                &merge.bases[0],
                checkout,
                incoming,
                &paths,
                validation
                    .as_ref()
                    .and_then(|error| error.downcast_ref::<CompletionImportRefusal>())
                    .map(|r| r.task),
            )?;
            (
                tasks.iter().map(git::GitTaskConflict::path).collect(),
                tasks,
            )
        } else {
            (
                parse_merge_tree_conflicted_paths(&merge.tree_result.stdout),
                Vec::new(),
            )
        };
        let private = match resolve_ref_oid(repo, &sync_ref).await? {
            Some(_) => RefTxOp::Verify {
                reference: &sync_ref,
                oid: self.base,
            },
            None => RefTxOp::Create {
                reference: &sync_ref,
                oid: self.base,
            },
        };
        service
            .lock_store_at(Utc::now())?
            .with_folder_import_basis(
                &service.project_id,
                &profile,
                self.head,
                self.base,
                false,
                |_| {
                    atomic_sync_ref_tx_sync(
                        repo,
                        &[
                            RefTxOp::Verify {
                                reference: &legacy_ref,
                                oid: checkout,
                            },
                            private,
                        ],
                    )
                },
            )?;
        let opened = open_isolated_conflict(
            repo,
            common,
            &service.project_id,
            self.options,
            &sync_ref,
            checkout,
            checkout,
            Some(self.base),
            incoming,
            notes,
            memories,
            paths,
            validation.as_ref().map(|_| merge.bases[0].as_str()),
            validation.as_ref().map(|error| ConflictValidation {
                error,
                tasks: &tasks,
                resolved_envelope_tree: (!merge.tree_result.status.success()).then_some(tree),
            }),
            self.opening,
            merge.shallow_bytes.as_deref(),
        )
        .await?;
        Ok(FolderGitConflict {
            state: opened.state,
            prior_imports: CommittedSyncImports::default(),
            tasks: if validation.is_some() {
                tasks
            } else {
                opened.tasks
            },
            validation_detail: validation.map(|err| format!("{err:#}")),
        })
    }
}

// The private parent can still show a deletion. On a live hold, pair
// the captured SQLite operands with just that path at the fetched commit.
// Do the Git work after leaving the export read transaction.
async fn compare_active_task(
    repo: &Path,
    tip: &str,
    incoming: &str,
    basis: &directory::FolderBasis,
    mut overlap: Box<TaskTextOverlap>,
    comparisons: Option<&mut TaskComparisonOutput>,
) -> Result<String> {
    ensure!(
        overlap.incoming_commit == tip,
        "held comparison basis moved during sync"
    );
    let bases = all_merge_bases(repo, tip, incoming).await?;
    check_merge_profiles(repo, basis, basis.memory_capable, incoming, &bases)?;
    let task = overlap.task;
    overlap.incoming = git::read_tasks_at(
        repo,
        &basis.project_id,
        incoming,
        [task],
        crate::operation_time::MINIMUM,
    )?
    .remove(&task)
    .context("missing result for held task")?;
    overlap.incoming_commit = incoming.to_owned();
    if let Some(document) = &overlap.incoming {
        crate::task_sync::validate_selected_documents(
            &crate::task_sync::ProjectDocument {
                project_id: basis.project_id.clone(),
                format: crate::task_sync::FORMAT.into(),
                notes_included: basis.profile.include_notes,
            },
            [document],
        )?;
    }
    Ok(overlap.active_run_detail(comparisons)?)
}

fn check_merge_profiles(
    code_checkout: &Path,
    local_basis: &directory::FolderBasis,
    local_memories: bool,
    incoming: &str,
    bases: &[String],
) -> Result<directory::FolderBasis> {
    let incoming_basis = directory::committed_folder_basis_in(code_checkout, incoming)?
        .context("the fetched data commit has no project envelope")?;
    ensure!(
        incoming_basis.project_id == local_basis.project_id
            && incoming_basis.profile.include_notes == local_basis.profile.include_notes,
        "the fetched data commit belongs to a different project or uses a different notes profile"
    );
    let incoming_memories = incoming_basis.memory_capable;
    if local_memories != incoming_memories {
        for base_oid in bases {
            ensure!(
                !directory::committed_folder_basis_in(code_checkout, base_oid)?
                    .is_some_and(|basis| basis.memory_capable),
                DROPPED_MEMORY_PROFILE
            );
        }
    }
    Ok(incoming_basis)
}

// A conflicted tree is useful only for seeding an isolated editor.
// Callers must separately admit a clean preview before relying on it.
struct PreviewTree {
    merge: DataMerge,
    tree: String,
    incoming_memories: bool,
    conflicted: bool,
}

async fn preview_data_tree(
    repo: &Path,
    common_git_dir: &Path,
    branch: &str,
    candidate: &str,
    tip: &str,
    basis: &directory::FolderBasis,
) -> Result<PreviewTree> {
    let merge = compute_data_merge(
        repo,
        common_git_dir,
        &basis.project_id,
        branch,
        candidate,
        tip,
        MergeHistory::Current,
    )
    .await?;
    let incoming_memories =
        check_merge_profiles(repo, basis, basis.memory_capable, tip, &merge.bases)?.memory_capable;
    let mut parts = merge.tree_result.stdout.split(|byte| *byte == 0);
    let mut tree = ordinary::oid(parts.next().context("missing preview merge tree")?)?;
    if !merge.tree_result.status.success() {
        let paths: Vec<_> = parts.by_ref().take_while(|p| !p.is_empty()).collect();
        ensure!(
            merge.tree_result.status.code() == Some(1),
            "failed to preview the data merge"
        );
        if !only_envelope_content_conflict(&paths, &mut parts) {
            return Ok(PreviewTree {
                merge,
                tree,
                incoming_memories,
                conflicted: true,
            });
        }
        let envelope = if !basis.memory_capable && incoming_memories {
            tip
        } else {
            candidate
        };
        tree = replace_tree_envelope_in(repo, &sync_admin_dir(common_git_dir)?, &tree, envelope)
            .await?;
    }
    Ok(PreviewTree {
        merge,
        tree,
        incoming_memories,
        conflicted: false,
    })
}

enum PreviewPurpose<'a> {
    Resolution,
    Checkout(Option<&'a CheckoutPreview<'a>>),
}

// Validate the tree that would follow an irreversible local import.
// The preview commit is not installed on any ref.
async fn preview_sync_merge(
    repo: &Path,
    common_git_dir: &Path,
    branch: &str,
    candidate: &str,
    tip: &str,
    purpose: PreviewPurpose<'_>,
) -> Result<(String, AdmittedMerge)> {
    let basis = directory::committed_folder_basis_in(repo, candidate)?
        .context("missing candidate data envelope")?;
    check_commit_in(repo, tip)?;
    let pending_export = || {
        format!(
            "legacy checkout {candidate} and remote {tip} conflict. Preserve the pending export and reconcile the two commits before retrying sync"
        )
    };
    let PreviewTree {
        merge,
        tree,
        incoming_memories,
        conflicted,
    } = preview_data_tree(repo, common_git_dir, branch, candidate, tip, &basis).await?;
    if conflicted {
        if let PreviewPurpose::Checkout(editable) = purpose {
            let checkout = editable.ok_or_else(|| anyhow::anyhow!(pending_export()))?;
            return Err(checkout
                .open(repo, common_git_dir, candidate, tip, &tree, &merge, None)
                .await?
                .into());
        }
        bail!("remote advance to {tip} conflicts with the resolved files");
    }
    let preview = commit_tree_in(
        repo,
        &tree,
        &[candidate, tip],
        "Merge shared project task data",
    )
    .await?;
    let memories = match admit_sync_candidate_commit(
        repo,
        &basis.project_id,
        &preview,
        basis.profile.include_notes,
        basis.memory_capable || incoming_memories,
    ) {
        Ok(admitted) => admitted.memory_capable,
        Err(err) => {
            if let PreviewPurpose::Checkout(editable) = purpose {
                let Some(checkout) = editable else {
                    return Err(err.context(pending_export()));
                };
                return Err(checkout
                    .open(
                        repo,
                        common_git_dir,
                        candidate,
                        tip,
                        &tree,
                        &merge,
                        Some(err),
                    )
                    .await?
                    .into());
            }
            return Err(err.context(format!(
                "remote advance to {tip} is incompatible with the resolved graph"
            )));
        }
    };
    Ok((
        preview,
        AdmittedMerge {
            local: candidate.to_owned(),
            incoming: tip.to_owned(),
            tree,
            memories,
        },
    ))
}

/// A merge may retry an already accepted hold only while the committed
/// path still has the same bytes (or is still absent).
fn unchanged_held_tasks(
    repo: &Path,
    before: &str,
    after: &str,
    held: &[TaskSyncTaskResult],
) -> Result<BTreeSet<WorkId>> {
    if held.is_empty() {
        return Ok(BTreeSet::new());
    }
    let changed = changed_task_paths(repo, before, after)?;
    Ok(held
        .iter()
        .map(|row| row.task)
        .filter(|id| !changed.contains(&format!(".engram/tasks/{}.json", id.0)))
        .collect())
}

pub(super) fn changed_task_paths(
    repo: &Path,
    before: &str,
    after: &str,
) -> Result<BTreeSet<String>> {
    task_delta_paths(repo, before, after, "--diff-filter=ACDMRTUXB")
}

fn task_delta_paths(
    repo: &Path,
    before: &str,
    after: &str,
    filter: &str,
) -> Result<BTreeSet<String>> {
    let paths = git::query_listing(
        repo,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            "--no-commit-id",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            filter,
            before,
            after,
            "--",
            ".engram/tasks",
        ],
        crate::operation_time::MINIMUM,
        git::MAX_LISTING_BYTES,
    )?;
    Ok(std::str::from_utf8(&paths)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
std::thread_local! {
    static NEXT_SYNC_GIT_VERSION: std::cell::Cell<Option<&'static [u8]>> = const { std::cell::Cell::new(None) };
}

async fn require_sync_git_version(repo: &Path) -> Result<()> {
    // Process-wide cache for the resolved Git binary's verified >= 2.43 check.
    static GIT_VERSION_OK: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    #[cfg(test)]
    if let Some(bytes) = NEXT_SYNC_GIT_VERSION.take() {
        return parse_sync_git_version(bytes);
    }
    if GIT_VERSION_OK.get().is_some() {
        return Ok(());
    }
    let bytes = ordinary::checked(
        git::command(repo, &["--version"]),
        "check Git version for sync",
    )
    .await?;
    parse_sync_git_version(&bytes)?;
    let _ = GIT_VERSION_OK.set(());
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error(
    "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`), found Git {major}.{minor}; upgrade Git or merge the data branch manually"
)]
struct OldSyncGit {
    major: u32,
    minor: u32,
}

fn parse_sync_git_version(bytes: &[u8]) -> Result<()> {
    let version = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim().strip_prefix("git version "));
    let mut parts = version.unwrap_or_default().split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok());
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok());
    match (major, minor) {
        (Some(major), Some(minor)) if (major, minor) >= (2, 43) => Ok(()),
        (Some(major), Some(minor)) => Err(OldSyncGit { major, minor }.into()),
        _ => bail!(
            "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`); could not determine Git version"
        ),
    }
}

async fn observe(code_checkout: &Path, route: &Route<'_>, branch: &str) -> Result<Option<String>> {
    route.verify(code_checkout).await?;
    let remote_ref = format!("refs/heads/{branch}");
    let result = ordinary::run_network(
        route.network(
            code_checkout,
            &["ls-remote", "--exit-code", "--refs", "--"],
            &[&remote_ref],
        ),
        "observe the data branch",
    )
    .await?;
    if result.status.code() == Some(2) && result.stdout.is_empty() {
        return Ok(None);
    }
    ensure!(
        result.status.success(),
        "Git could not observe the configured data branch (ls-remote over {} returned {})",
        route.transport(),
        result.status
    );
    let row = std::str::from_utf8(&result.stdout)?.trim_end_matches(['\r', '\n']);
    let (oid, reference) = row
        .split_once('\t')
        .context("invalid Git remote data ref")?;
    ensure!(reference == remote_ref, "unexpected Git remote data ref");
    let incoming = ordinary::oid(oid.as_bytes())?;
    Ok(Some(incoming))
}

async fn fetch(
    code_checkout: &Path,
    common_git_dir: &Path,
    mut route: Route<'_>,
    branch: &str,
    local_tip: &str,
) -> Result<Option<String>> {
    let Some(incoming) = observe(code_checkout, &route, branch).await? else {
        route.record(code_checkout, None).await?;
        return Ok(None);
    };
    route.record_first(&incoming)?;
    if local_tip != incoming
        && (common_git_dir.join("shallow").try_exists()?
            || !commit_exists_in(code_checkout, &incoming).await?)
    {
        route.verify(code_checkout).await?;
        ordinary::checked_network(
            route.network(
                code_checkout,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--no-write-fetch-head",
                    "--",
                ],
                &[&incoming],
            ),
            "fetch the data commit",
        )
        .await
        .with_context(|| format!("sync fetch over {} failed", route.transport()))?;
    }
    // Record the bound peer before any document checks, conflict
    // continuation or import can fail and leave local edits for retry.
    route.record(code_checkout, Some(&incoming)).await?;
    Ok(Some(incoming))
}

async fn merge_base(repo: &Path, local: &str, incoming: &str) -> Result<String> {
    ordinary::oid(
        &ordinary::checked(
            git::command(repo, &["merge-base", local, incoming]),
            "find the common data history",
        )
        .await?,
    )
}

async fn all_merge_bases(repo: &Path, local: &str, incoming: &str) -> Result<Vec<String>> {
    let oids = parse_merge_bases_output(git::command(
        repo,
        &["merge-base", "--all", local, incoming],
    ))
    .await?;
    ensure!(
        !oids.is_empty(),
        "Git merge-base --all returned no common data history"
    );
    Ok(oids)
}

async fn all_merge_bases_optional_in_env(
    merge_env: &IsolatedMergeEnv,
    local: &str,
    incoming: &str,
) -> Result<Vec<String>> {
    parse_merge_bases_output(merge_env.command(&["merge-base", "--all", local, incoming], false)?)
        .await
}

async fn parse_merge_bases_output(cmd: std::process::Command) -> Result<Vec<String>> {
    let out = ordinary::run(cmd, "find all common data history merge bases").await?;
    if out.status.code() == Some(1) && out.stdout.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        out.status.success(),
        "Git find all common data history merge bases failed ({})",
        out.status
    );
    let mut oids = Vec::new();
    for line in std::str::from_utf8(&out.stdout)?.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            oids.push(ordinary::oid(trimmed.as_bytes())?);
        }
    }
    Ok(oids)
}

/// Verify that `git merge-tree --write-tree --name-only -z` reported ONLY a
/// content conflict on `.engram/project.json` (and no directory-rename,
/// modify/delete, or other hidden conflict types in informational records).
fn only_envelope_content_conflict<'a>(
    conflicted: &[&[u8]],
    rest: &mut impl Iterator<Item = &'a [u8]>,
) -> bool {
    if conflicted != [b".engram/project.json".as_slice()] {
        return false;
    }
    let mut saw_envelope_conflict = false;
    while let Some(first) = rest.next() {
        if first.is_empty() {
            break;
        }
        let Ok(count_str) = std::str::from_utf8(first) else {
            return false;
        };
        let Ok(num_paths) = count_str.parse::<usize>() else {
            return false;
        };
        if num_paths == 0 {
            return false;
        }
        let mut paths = Vec::with_capacity(num_paths);
        for _ in 0..num_paths {
            let Some(path) = rest.next() else {
                return false;
            };
            paths.push(path);
        }
        let (Some(conflict_type), Some(_message)) = (rest.next(), rest.next()) else {
            return false;
        };
        if conflict_type == b"Auto-merging" {
            continue;
        }
        if conflict_type == b"CONFLICT (contents)"
            && paths.as_slice() == [b".engram/project.json".as_slice()]
        {
            saw_envelope_conflict = true;
            continue;
        }
        return false;
    }
    saw_envelope_conflict
}

struct DataMerge {
    tree_result: ordinary::Output,
    shallow_bytes: Option<Vec<u8>>,
    // Same nonempty ancestry view for profile checks and comparison text.
    bases: Vec<String>,
    incremental_bounds: bool,
}

enum MergeHistory<'a> {
    Current,
    RecordedTaskBasis(&'a FolderSource),
    // Reproduce the conflicting paths without retaining any merge objects.
    VerifyChoices { refused: bool },
    // None explicitly means the original merge used complete history.
    Recorded(Option<&'a str>),
    // The exact resolution needs the numbered stage records as well as the tree.
    Resolution(Option<&'a str>),
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Verifying a completion choice requires Git 2.43 or newer, even on fast-forward. Upgrade Git and retry sync"
)]
struct ChoiceGitVersion;

/// Reuse the opening's shallow boundary even if the repository has since
/// deepened. In a mixed editor the real Git comparison is the private one.
pub(super) async fn completion_bases(
    common: &Path,
    state: &SyncConflictState,
) -> Result<Vec<String>> {
    let recorded = match &state.opening.held {
        Some(held) => held
            .private
            .as_ref()
            .context("missing private comparison")?
            .shallow
            .as_deref(),
        None => state
            .comparison
            .as_ref()
            .context("missing Git comparison")?
            .shallow
            .as_deref(),
    };
    // Older validation records kept only the first best base. End the
    // walk there: every other original best base had paths from both
    // parents bypassing it. Deepening cannot hide such a path behind
    // that base when its own parents are cut off.
    let legacy = state
        .refused_completion()
        .filter(|_| recorded.is_none())
        .zip(
            state
                .comparison
                .as_ref()
                .and_then(|c| c.validation_base.as_deref()),
        );
    let boundary;
    let shallow = if let Some((_, base)) = legacy {
        crate::task_sync::ledger::oid(base)?;
        boundary = format!("{base}\n");
        Some(boundary.as_str())
    } else {
        recorded.filter(|data| !data.is_empty())
    };
    let staging = branch_staging_dir(common, &state.project_id, &state.branch)?;
    let env = IsolatedMergeEnv::new(
        &staging,
        common,
        state.local_parent.len(),
        shallow.map(str::as_bytes),
    )?;
    let result =
        all_merge_bases_optional_in_env(&env, &state.local_parent, &state.incoming_parent).await;
    let bases = if let Some((id, base)) = legacy {
        let gap = || {
            super::task_sync_completion::InvalidChoice::history(
                state,
                id,
                "Saved comparison lacks the original shallow boundary and cannot establish the original merge bases",
            )
        };
        let bases = result.with_context(gap)?;
        ensure!(bases.as_slice() == [base], gap());
        bases
    } else if let Some(id) = state.refused_completion() {
        let gap = || {
            super::task_sync_completion::InvalidChoice::history(
                state,
                id,
                "Cannot establish the merge bases from the saved history",
            )
        };
        let bases = result.with_context(gap)?;
        ensure!(!bases.is_empty(), gap());
        bases
    } else {
        result?
    };
    ensure!(
        !bases.is_empty() && bases.len() <= MAX_RECURSIVE_MERGE_BASES,
        "cannot establish bounded completion ancestry"
    );
    Ok(bases)
}

pub(super) struct CompletionReplay {
    pub conflicts: Vec<String>,
    pub bases: Vec<String>,
}

// Replay the real parents, even when opening used a scratch operand.
// Each marker must reproduce its own opening topology.
pub(super) async fn replay_completion_merge(
    repo: &Path,
    project: &crate::ProjectId,
    sync_ref: &str,
    left: &str,
    right: &str,
    kind: ChoiceKind,
) -> Result<Option<CompletionReplay>> {
    let refused = kind != ChoiceKind::Content;
    let common = data_worktree::sync_common_dir(repo)?;
    let branch = sync_ref
        .strip_prefix("refs/engram/data/")
        .context("invalid private sync ref")?;
    let merge = compute_data_merge(
        repo,
        &common,
        project,
        branch,
        left,
        right,
        MergeHistory::VerifyChoices { refused },
    )
    .await?;
    let conflicts = match merge.tree_result.status.code() {
        Some(0) => Vec::new(),
        Some(1) if kind == ChoiceKind::FastForward => return Ok(None),
        Some(1) if refused => {
            let mut parts = merge.tree_result.stdout.split(|byte| *byte == 0).skip(1);
            let paths = parts
                .by_ref()
                .take_while(|p| !p.is_empty())
                .collect::<Vec<_>>();
            if !only_envelope_content_conflict(&paths, &mut parts) {
                return Ok(None);
            }
            Vec::new()
        }
        Some(1) => parse_merge_tree_conflicted_paths(&merge.tree_result.stdout),
        _ => bail!("Git could not verify completion conflict paths"),
    };
    if kind == ChoiceKind::FastForward && (left == right || merge.bases.as_slice() != [left]) {
        return Ok(None);
    }
    if kind == ChoiceKind::Divergent && merge.bases.iter().any(|base| base == left || base == right)
    {
        return Ok(None);
    }
    Ok(Some(CompletionReplay {
        conflicts,
        bases: merge.bases,
    }))
}

/// Ref import selects its delta synchronously, before taking the store writer.
/// Run the existing async merge in a scoped worker so this also works on the
/// CLI's current-thread runtime. Only marked completion changes reach here.
pub(super) fn completion_conflicts(
    repo: &Path,
    project: &crate::ProjectId,
    sync_ref: &str,
    left: &str,
    right: &str,
    kind: ChoiceKind,
) -> Result<Option<CompletionReplay>> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(replay_completion_merge(
                    repo, project, sync_ref, left, right, kind,
                ))
            })?
            .join()
            .map_err(|_| anyhow::anyhow!("completion conflict verification failed"))?
    })
}

async fn compute_data_merge(
    code_checkout: &Path,
    common_git_dir: &Path,
    project: &crate::ProjectId,
    branch: &str,
    local: &str,
    incoming: &str,
    history: MergeHistory<'_>,
) -> Result<DataMerge> {
    // Previews can authorize an irreversible import before the final merge.
    // Require attribute isolation for both paths before staging anything.
    let verifying = matches!(history, MergeHistory::VerifyChoices { .. });
    if let Err(error) = require_sync_git_version(code_checkout).await {
        if verifying && error.is::<OldSyncGit>() {
            return Err(ChoiceGitVersion.into());
        }
        return Err(error);
    }
    // Pin the repository's shallow boundary ONCE and use the exact same
    // `IsolatedMergeEnv` ancestry view for pre-merge merge-base closure
    // bounding, `git merge-tree --write-tree`, and isolated conflict staging.
    let shallow_bytes = match history {
        // Never let a local shallow file hide an ancestor relationship
        // from either side of a clean-merge decision. Missing objects
        // must stop verification rather than create artificial divergence.
        MergeHistory::VerifyChoices { refused: true } => None,
        MergeHistory::Current
        | MergeHistory::RecordedTaskBasis(_)
        | MergeHistory::VerifyChoices { refused: false } => {
            read_repo_shallow_bytes(common_git_dir)?
        }
        MergeHistory::Recorded(saved) => saved.map(|data| data.as_bytes().to_vec()),
        MergeHistory::Resolution(saved) => saved
            .filter(|data| !data.is_empty())
            .map(|data| data.as_bytes().to_vec()),
    };
    let staging_dir = branch_staging_dir(common_git_dir, project, branch)?;
    let merge_env = IsolatedMergeEnv::new(
        &staging_dir,
        common_git_dir,
        local.len(),
        shallow_bytes.as_deref(),
    )?;

    let env_bases = all_merge_bases_optional_in_env(&merge_env, local, incoming).await?;
    ensure!(
        !env_bases.is_empty(),
        "Git merge-base --all returned no common data history in isolated merge environment"
    );
    let mut commits_to_bound = BTreeSet::new();
    commits_to_bound.insert(local.to_owned());
    commits_to_bound.insert(incoming.to_owned());
    let mut base_closure = Vec::new();
    let mut seen_bases = BTreeSet::new();
    for oid in &env_bases {
        if commits_to_bound.insert(oid.clone()) {
            ensure!(
                commits_to_bound.len() <= MAX_RECURSIVE_MERGE_BASES,
                "divergent data history has too many merge bases to bound safely"
            );
        }
        if seen_bases.insert(oid.clone()) {
            base_closure.push(oid.clone());
        }
    }
    let mut idx = 0;
    while idx < base_closure.len() {
        for prev in 0..idx {
            let sub_bases = all_merge_bases_optional_in_env(
                &merge_env,
                &base_closure[prev],
                &base_closure[idx],
            )
            .await?;
            for oid in sub_bases {
                if commits_to_bound.insert(oid.clone()) {
                    ensure!(
                        commits_to_bound.len() <= MAX_RECURSIVE_MERGE_BASES,
                        "divergent data history has too many recursive merge bases to bound safely"
                    );
                }
                if seen_bases.insert(oid.clone()) {
                    base_closure.push(oid);
                }
            }
        }
        idx += 1;
    }
    let incremental_bounds = if let (MergeHistory::RecordedTaskBasis(source), [base]) =
        (&history, env_bases.as_slice())
    {
        verify_task_merge_bounds(
            code_checkout,
            common_git_dir,
            project,
            source,
            base,
            incoming,
        )
        .await
        .is_ok()
    } else {
        false
    };
    if !incremental_bounds {
        for oid in &commits_to_bound {
            admit_tree_structure_and_bounds_in(code_checkout, oid, false)?;
        }
    }

    let mut args = vec!["merge-tree", "--write-tree"];
    if !matches!(history, MergeHistory::Resolution(_)) {
        args.push("--name-only");
    }
    args.extend(["-z", local, incoming]);
    let merge_tree_cmd = merge_env.command(&args, !verifying)?;
    let tree_result = ordinary::run(
        merge_tree_cmd,
        "compute the exact divergent data merge tree",
    )
    .await?;
    drop(merge_env);
    if tree_result.status.code() == Some(129) {
        if verifying {
            bail!(
                "Git could not run merge-tree to verify a completion choice. Check Git support and retry sync"
            );
        }
        bail!(
            "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`); upgrade Git or merge the data branch manually and rerun sync"
        );
    }
    Ok(DataMerge {
        tree_result,
        shallow_bytes,
        bases: env_bases,
        incremental_bounds,
    })
}

async fn verify_task_merge_bounds(
    repo: &Path,
    common_git_dir: &Path,
    project: &crate::ProjectId,
    source: &FolderSource,
    base: &str,
    incoming: &str,
) -> Result<()> {
    let local = git::task_merge_delta(repo, project, source, &source.commit)?;
    let base = git::task_merge_delta(repo, project, source, base)?;
    let incoming = git::task_merge_delta(repo, project, source, incoming)?;
    // Git canonicalizes modes in diff output. Replaying both directions
    // across the task changes forces Git to rewrite the flat tasks tree and
    // proves exact raw tree identity, including modes and empty directories.
    ensure!(
        base.changes_tasks(),
        "no task change to verify the recorded merge tree"
    );
    let admin = sync_admin_dir(common_git_dir)?;
    data_worktree::verify_merge_tree_deltas(
        repo,
        &admin,
        &local.tree,
        &[
            (&base.tree, base.index_updates(false)),
            (&local.tree, base.index_updates(true)),
            (&incoming.tree, incoming.index_updates(false)),
        ],
    )
    .await
}

async fn pending_operand(
    repo: &Path,
    common: &Path,
    local: &str,
    omitted: &BTreeSet<WorkId>,
) -> Result<String> {
    require_sync_git_version(repo).await?;
    let admin = sync_admin_dir(common)?;
    let paths = omitted
        .iter()
        .map(|id| (format!("tasks/{}.json", id.0), None))
        .collect();
    let tree = build_tree_from_admitted_paths(repo, &admin, Some(local), &paths).await?;
    commit_tree_in(
        repo,
        &tree,
        &[local],
        "Compare local edits before pending restoration",
    )
    .await
}

fn verify_claimed_pending_peer(
    repo: &Path,
    project: &ProjectDocument,
    incoming: &str,
    overlaps: &[ReleasedTask],
    unmerged_held: &BTreeSet<WorkId>,
    latest: Option<&BTreeMap<WorkId, Option<crate::task_sync::TaskDocument>>>,
) -> Result<()> {
    // Capture used the confirmed tip. A fetched edit can add governing
    // changes before the editor opens. Use the actual peer side where the
    // combined preview holds Git markers.
    let claimed = overlaps.iter().filter(|entry| entry.keep_live_claim);
    let claimed_unmerged: BTreeSet<_> = claimed
        .clone()
        .map(|entry| entry.comparison.task)
        .filter(|task| unmerged_held.contains(task))
        .collect();
    let fetched = git::read_resolution_task_proof_at(
        repo,
        project,
        incoming,
        &claimed_unmerged,
        directory::MAX_TREE_BYTES,
    )?;
    for entry in claimed.map(|entry| &entry.comparison) {
        let peer = if unmerged_held.contains(&entry.task) {
            fetched.get(&entry.task).and_then(Option::as_ref)
        } else {
            latest
                .map_or(entry.incoming.as_ref(), |docs| {
                    docs.get(&entry.task).and_then(Option::as_ref)
                })
                .filter(|doc| {
                    crate::task_sync::validate_selected_documents(project, [*doc]).is_ok()
                })
        };
        let title_only = match (entry.base.as_ref(), peer) {
            (Some(base), Some(peer)) => same_open_planning_except_title(base, peer),
            _ => false,
        };
        if !title_only {
            return Err(anyhow::Error::new(TaskSyncRefusal::ActiveRun.invalid(format!(
                "Task {} is held (active_run). After release, rerun your original sync invocation with the same options",
                entry.task.0
            )))
            .context(ActiveRunHold::Held(entry.task.0)));
        }
    }
    Ok(())
}

// A pending edit is already present in Git. Recover its three versions
// from the importer's comparison instead of treating the private commit
// as an agreed baseline. The ordinary publisher rechecks the selected
// documents in the SQLite writer before updating the ref.
#[allow(clippy::too_many_arguments)]
async fn reconcile_released_planning(
    repo: &Path,
    common: &Path,
    options: &FolderSyncOptions<'_>,
    tip: &str,
    incoming: &str,
    basis: &directory::FolderBasis,
    opening: &ConflictOpening,
    overlaps: &[ReleasedTask],
    omitted: &BTreeSet<WorkId>,
    publish: impl FnOnce(
        &str,
        MergeAdmission<'_>,
        Vec<TaskTextOverlap>,
    ) -> std::result::Result<Vec<TaskSyncTaskResult>, MergeDryRunFailure>,
) -> Result<Option<(String, bool, Vec<TaskSyncTaskResult>)>> {
    let project = &basis.project_id;
    let notes = basis.profile.include_notes;
    // Only a divergence needs a Git merge to determine the peer side.
    // For a descendant inspect the envelope and pending IDs first, so
    // one-sided advances stay on the incremental fast-forward path.
    let mut preview = None;
    let mut descendant = None;
    let mut operand = None;
    let source = if incoming == tip || is_ancestor_in(repo, incoming, tip).await? {
        tip.to_owned()
    } else if is_ancestor_in(repo, tip, incoming).await? {
        check_commit_in(repo, incoming)?;
        descendant = Some(check_merge_profiles(
            repo,
            basis,
            basis.memory_capable,
            incoming,
            &[tip.to_owned()],
        )?);
        incoming.to_owned()
    } else {
        check_commit_in(repo, incoming)?;
        if !omitted.is_empty() {
            operand = Some(pending_operand(repo, common, tip, omitted).await?);
        }
        let local = operand.as_deref().unwrap_or(tip);
        let tree = preview_data_tree(repo, common, options.branch, local, incoming, basis).await?;
        admit_tree_structure_and_bounds_in(repo, &tree.tree, tree.conflicted)?;
        // Use the real exchange parents so this very commit can be
        // published if the released edits are already in its tree.
        let combined = commit_tree_in(
            repo,
            &tree.tree,
            &[tip, incoming],
            "Merge released project task planning",
        )
        .await?;
        preview = Some(tree);
        combined
    };
    let other_paths = preview
        .as_ref()
        .filter(|p| p.conflicted)
        .map(|p| parse_merge_tree_conflicted_paths(&p.merge.tree_result.stdout))
        .unwrap_or_default();
    // Never decode a marker-bearing preview as a task. Keep Git's
    // conflict stages alongside the original SQLite comparison.
    let unmerged_held: BTreeSet<_> = overlaps
        .iter()
        .map(|e| e.comparison.task)
        .filter(|id| {
            other_paths
                .binary_search(&format!(".engram/tasks/{}.json", id.0))
                .is_ok()
        })
        .collect();
    let mut latest = if source == tip {
        None
    } else {
        Some(git::read_tasks_at(
            repo,
            project,
            &source,
            overlaps
                .iter()
                .map(|entry| entry.comparison.task)
                .filter(|id| !unmerged_held.contains(id)),
            crate::operation_time::MINIMUM,
        )?)
    };
    verify_claimed_pending_peer(
        repo,
        &resolution_proof_project(project, notes),
        incoming,
        overlaps,
        &unmerged_held,
        latest.as_ref(),
    )?;
    let mut agreed = std::collections::BTreeMap::new();
    let mut current = std::collections::BTreeMap::new();
    let mut paths = BTreeSet::new();
    for ReleasedTask {
        comparison: entry,
        publication,
        ..
    } in overlaps
    {
        ensure!(
            entry.incoming_commit == tip,
            "held comparison commit changed during sync"
        );
        // Only genuine overlaps are decisions. Other tasks will pass
        // through normal admission, including on a mixed resolution.
        if let Some(peer) = latest
            .as_ref()
            .and_then(|docs| docs.get(&entry.task)?.as_ref())
            && entry
                .base
                .iter()
                .chain(&entry.local)
                .any(|doc| crate::task_sync::shared::governing_equal(doc, peer))
        {
            continue;
        }
        let path = format!("tasks/{}.json", entry.task.0);
        paths.insert(format!(".engram/{path}"));
        agreed.insert(
            path.clone(),
            entry
                .base
                .as_ref()
                .map(crate::task_sync::pretty)
                .transpose()?,
        );
        current.insert(path, Some(crate::task_sync::pretty(publication)?));
    }
    if paths.is_empty() {
        return Ok(None);
    }
    require_sync_git_version(repo).await?;
    let admin = sync_admin_dir(common)?;
    let mut private = None;
    let mut validation = None;
    let required = basis.memory_capable || preview.as_ref().is_some_and(|p| p.incoming_memories);
    let source_basis = if let Some(preview) = &preview {
        // The private merge tree already contains Git's markers. Keep
        // those files intact when staging the independent held edits.
        let admitted = if preview.conflicted {
            None
        } else {
            match admit_sync_candidate_commit(repo, project, &source, notes, required) {
                Ok(envelope) => Some(envelope),
                Err(error) => {
                    validation = Some(error);
                    None
                }
            }
        };
        if admitted.is_none() {
            admit_sync_candidate_commit(repo, project, incoming, notes, preview.incoming_memories)?;
            private = Some(PrivateComparison {
                operand,
                unmerged_held,
                held_tasks: paths
                    .iter()
                    .map(|path| git::task_path(path))
                    .collect::<Result<_>>()?,
                validation_base: (!preview.conflicted).then(|| preview.merge.bases[0].clone()),
                shallow: preview
                    .merge
                    .shallow_bytes
                    .as_deref()
                    .map(std::str::from_utf8)
                    .transpose()?
                    .map(str::to_owned),
            });
        }
        admitted
    } else if source == tip {
        // Pending holds come from the exact confirmed import or export
        // head. There is no new peer tree to admit on this path.
        Some(basis.clone())
    } else {
        // Only the held paths differ between the descendant and the
        // scratch operands. Admit the final delta from the confirmed
        // tip once, including the peer's independent changes.
        descendant
    };
    let memories = source_basis.as_ref().map_or(required, |b| b.memory_capable);
    let base_tree = build_tree_from_admitted_paths(repo, &admin, Some(&source), &agreed).await?;
    let local_tree = build_tree_from_admitted_paths(repo, &admin, Some(&source), &current).await?;
    admit_tree_structure_and_bounds_in(repo, &base_tree, private.is_some())?;
    admit_tree_structure_and_bounds_in(repo, &local_tree, private.is_some())?;
    // Preserve a scratch operand needed for conflict redisplay through
    // the comparison pin only. It must never be a publication parent.
    let mut comparison_parents = vec![source.as_str()];
    if let Some(scratch) = private.as_ref().and_then(|p| p.operand.as_deref()) {
        comparison_parents.push(scratch);
    }
    let base = commit_tree_in(
        repo,
        &base_tree,
        &comparison_parents,
        "Compare agreed planning before hold",
    )
    .await?;
    let local = commit_tree_in(
        repo,
        &local_tree,
        &[&base],
        "Compare local planning after release",
    )
    .await?;
    // Governing documents can differ on both sides without touching
    // the same lines. Merge the held edits against their agreed bytes,
    // then publish only the tree, with the real exchange parents.
    if let Some(source_basis) = source_basis {
        let tree = build_tree_from_admitted_paths(
            repo,
            &admin,
            Some(&source),
            &std::collections::BTreeMap::new(),
        )
        .await?;
        let peer = commit_tree_in(repo, &tree, &[&base], "Compare held peer planning").await?;
        // All three comparison commits inherit the admitted source envelope.
        // The peer may have enabled memories since the private tip.
        let merged =
            preview_data_tree(repo, common, options.branch, &local, &peer, &source_basis).await?;
        if !merged.conflicted {
            let parents = [tip, incoming];
            // An interrupted publication may already contain these
            // edits, even after merging an independent peer advance.
            let candidate = if merged.tree == tree {
                source.clone()
            } else {
                commit_tree_in(
                    repo,
                    &merged.tree,
                    if source == tip {
                        &parents[..1]
                    } else {
                        &parents
                    },
                    "Merge released project task planning",
                )
                .await?
            };
            let admitted = if preview.is_none() {
                Ok(MergeAdmission::FromTip {
                    source: &source,
                    basis: &source_basis,
                })
            } else if candidate == source {
                Ok(MergeAdmission::Full { memories })
            } else {
                admit_sync_candidate_commit(repo, project, &candidate, notes, memories).map(|b| {
                    MergeAdmission::Full {
                        memories: b.memory_capable,
                    }
                })
            };
            let admission = admitted
                .map_err(MergeDryRunFailure::Other)
                .and_then(|admission| {
                    // Authorize only these overlaps. The writer checks the
                    // original agreed and local versions again before CAS.
                    let resolutions = overlaps
                        .iter()
                        .map(|released| &released.comparison)
                        .filter(|entry| {
                            paths.contains(&format!(".engram/tasks/{}.json", entry.task.0))
                        })
                        .cloned()
                        .map(|mut entry| {
                            if let Some(docs) = &mut latest {
                                entry.incoming = docs.remove(&entry.task).flatten();
                            }
                            entry
                        })
                        .collect();
                    publish(&candidate, admission, resolutions)
                        .map(|held| (admission.memories(), held))
                });
            match admission {
                Ok((include, held)) => return Ok(Some((candidate, include, held))),
                Err(MergeDryRunFailure::HoldOnly(error)) => return Err(error),
                Err(MergeDryRunFailure::Other(error)) => validation = Some(error),
            }
        }
    }
    if preview.is_none() && source != tip {
        // An editor can retain any of the peer's files. Validate its
        // actual parent before pinning it on the conflict path.
        admit_sync_candidate_commit(repo, project, &source, notes, memories)?;
    }
    // The editor and redisplay use only export-eligible operands. For
    // a later resume, retain any differing comparison documents outside
    // the staged tree and outside the publication ancestry.
    let mut originals = std::collections::BTreeMap::new();
    for ReleasedTask {
        comparison,
        publication,
        ..
    } in overlaps
    {
        let path = format!("tasks/{}.json", comparison.task.0);
        if current.contains_key(&path) && comparison.local.as_ref() != Some(publication) {
            originals.insert(
                path,
                comparison
                    .local
                    .as_ref()
                    .map(crate::task_sync::pretty)
                    .transpose()?,
            );
        }
    }
    let captured = if originals.is_empty() {
        None
    } else {
        let tree = build_tree_from_admitted_paths(repo, &admin, Some(&local), &originals).await?;
        admit_tree_structure_and_bounds_in(repo, &tree, private.is_some())?;
        Some(commit_tree_in(repo, &tree, &[&local], "Retain exact local comparison").await?)
    };
    let mut stage = local.clone();
    if let Some(comparison) = &private
        && !comparison.unmerged_held.is_empty()
    {
        // Leave the marker bytes identical on both staging sides. Pin
        // the unmodified SQLite snapshot separately for stale checks.
        for id in &comparison.unmerged_held {
            let path = format!("tasks/{}.json", id.0);
            current.remove(&path);
            paths.remove(&format!(".engram/{path}"));
        }
        let tree = build_tree_from_admitted_paths(repo, &admin, Some(&source), &current).await?;
        admit_tree_structure_and_bounds_in(repo, &tree, true)?;
        stage = commit_tree_in(repo, &tree, &[&base], "Keep private task conflict stages").await?;
    }
    let mut tasks =
        git::GitTaskConflict::held_inputs(repo, project, &base, &local, &source, &paths)?;
    if let Some(comparison) = &private {
        let other = comparison
            .inputs(
                repo,
                common,
                project,
                options.branch,
                tip,
                incoming,
                (&base, &local),
                preview.as_ref(),
            )
            .await?;
        paths.extend(other_paths);
        paths.extend(other.iter().map(git::GitTaskConflict::path));
        tasks.extend(other);
    }
    let mut opening = opening.clone();
    opening.held = Some(HeldOperands {
        local: local.clone(),
        captured,
        incoming: source,
        private,
    });
    let opened = open_isolated_conflict(
        repo,
        common,
        project,
        options,
        &sync_ref_name(options.branch),
        tip,
        &stage,
        None,
        incoming,
        notes,
        memories,
        paths.into_iter().collect(),
        Some(&base),
        validation.as_ref().map(|error| ConflictValidation {
            error,
            tasks: &tasks,
            resolved_envelope_tree: None,
        }),
        &opening,
        read_repo_shallow_bytes(common)?.as_deref(),
    )
    .await?;
    Err(FolderGitConflict {
        state: opened.state,
        tasks,
        validation_detail: validation.map(|err| format!("{err:#}")),
        prior_imports: CommittedSyncImports::default(),
    }
    .into())
}

fn fast_forward_inputs(
    repo: &Path,
    project: &crate::ProjectId,
    local: &str,
    incoming: &str,
    id: WorkId,
) -> Result<Vec<git::GitTaskConflict>> {
    git::GitTaskConflict::validation_inputs(
        repo,
        project,
        local,
        local,
        incoming,
        &BTreeSet::from([format!(".engram/tasks/{}.json", id.0)]),
        Some(id),
    )
}

async fn retry_comparison(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    comparison: &super::task_sync_conflict::ConflictComparison,
) -> Result<(Vec<git::GitTaskConflict>, Option<String>)> {
    let local = &state.local_parent;
    let incoming = &state.incoming_parent;
    check_commit_in(repo, local)?;
    check_commit_in(repo, incoming)?;
    let reason = comparison.constraint.map(|issue| issue.reason().to_owned());
    if state.fast_forward_refusal()
        && let Some(id) = state.refused_completion()
    {
        return Ok((
            fast_forward_inputs(repo, &state.project_id, local, incoming, id)?,
            reason,
        ));
    }
    if let Some(held) = &state.opening.held {
        let base = comparison
            .validation_base
            .as_deref()
            .context("missing agreed versions for held tasks")?;
        let decisions = conflict_task_ids(repo, state)?;
        let released = held.private.as_ref().map_or(&decisions, |p| &p.held_tasks);
        let paths = released
            .iter()
            .filter(|id| {
                held.private
                    .as_ref()
                    .is_none_or(|p| !p.unmerged_held.contains(id))
            })
            .map(|id| format!(".engram/tasks/{}.json", id.0))
            .collect();
        let mut tasks = git::GitTaskConflict::held_inputs(
            repo,
            &state.project_id,
            base,
            &held.local,
            &held.incoming,
            &paths,
        )?;
        let mut detail = None;
        if let Some(private) = &held.private {
            tasks.extend(
                private
                    .inputs(
                        repo,
                        common,
                        &state.project_id,
                        &state.branch,
                        local,
                        incoming,
                        (base, &held.local),
                        None,
                    )
                    .await?,
            );
            detail = private
                .validation_base
                .as_ref()
                .map(|base| format!("original comparison against {base}, edited files preserved"));
        }
        return Ok((tasks, reason.or(detail)));
    }
    let scratch;
    let operand = if comparison.omitted.is_empty() {
        local.as_str()
    } else {
        scratch = pending_operand(repo, common, local, &comparison.omitted).await?;
        scratch.as_str()
    };
    if let Some(base) = &comparison.validation_base {
        check_commit_in(repo, base)?;
        let paths = changed_task_paths(repo, operand, incoming)?;
        let tasks = git::GitTaskConflict::validation_inputs(
            repo,
            &state.project_id,
            base,
            operand,
            incoming,
            &paths,
            state.refused_completion(),
        )?;
        return Ok((
            tasks,
            reason.or_else(|| {
                Some(format!(
                    "original comparison against {base}, edited files preserved"
                ))
            }),
        ));
    }
    let tasks = replay_private_stages(
        repo,
        common,
        &state.project_id,
        &state.branch,
        operand,
        incoming,
        comparison.shallow.as_deref(),
    )
    .await?;
    Ok((tasks, None))
}

async fn replay_private_stages(
    repo: &Path,
    common: &Path,
    project: &crate::ProjectId,
    branch: &str,
    local: &str,
    incoming: &str,
    shallow: Option<&str>,
) -> Result<Vec<git::GitTaskConflict>> {
    // Apply the same isolated ancestry, bounds and Git version checks as
    // the original merge, including for synthesized multi-base stages.
    let merge = compute_data_merge(
        repo,
        common,
        project,
        branch,
        local,
        incoming,
        MergeHistory::Recorded(shallow),
    )
    .await?;
    ensure!(
        merge.tree_result.status.code() == Some(1),
        "the pinned merge no longer reproduces the conflict"
    );
    let tree = merge
        .tree_result
        .stdout
        .split(|byte| *byte == 0)
        .next()
        .context("missing conflict tree")?;
    admit_tree_structure_and_bounds_in(repo, &ordinary::oid(tree)?, true)?;
    private_stages(
        common,
        project,
        branch,
        local,
        incoming,
        merge.shallow_bytes.as_deref(),
    )
    .await
}

async fn private_stages(
    common: &Path,
    project: &crate::ProjectId,
    branch: &str,
    local: &str,
    incoming: &str,
    shallow: Option<&[u8]>,
) -> Result<Vec<git::GitTaskConflict>> {
    let staging = branch_staging_dir(common, project, branch)?;
    let mut env = IsolatedMergeEnv::new(&staging, common, local.len(), shallow)?;
    super::task_sync_conflict::stage_conflict(&mut env, local, incoming, true).await
}

impl PrivateComparison {
    #[allow(clippy::too_many_arguments)]
    async fn inputs(
        &self,
        repo: &Path,
        common: &Path,
        project: &crate::ProjectId,
        branch: &str,
        local: &str,
        incoming: &str,
        (agreed, captured): (&str, &str),
        preview: Option<&PreviewTree>,
    ) -> Result<Vec<git::GitTaskConflict>> {
        let tip = local;
        let local = self.operand.as_deref().unwrap_or(local);
        let mut tasks = if let Some(base) = &self.validation_base {
            let paths = changed_task_paths(repo, local, incoming)?;
            git::GitTaskConflict::validation_inputs(
                repo, project, base, local, incoming, &paths, None,
            )?
        } else if let Some(preview) = preview {
            private_stages(
                common,
                project,
                branch,
                local,
                incoming,
                preview.merge.shallow_bytes.as_deref(),
            )
            .await?
        } else {
            replay_private_stages(
                repo,
                common,
                project,
                branch,
                local,
                incoming,
                self.shallow.as_deref(),
            )
            .await?
        };
        if !self.unmerged_held.is_empty() {
            let paths = self
                .unmerged_held
                .iter()
                .map(|id| format!(".engram/tasks/{}.json", id.0))
                .collect();
            let held =
                git::GitTaskConflict::held_inputs(repo, project, agreed, captured, tip, &paths)?;
            git::GitTaskConflict::attach_held_inputs(&mut tasks, held)?;
        }
        let held_paths: BTreeSet<_> = self
            .held_tasks
            .difference(&self.unmerged_held)
            .map(|task| format!(".engram/tasks/{}.json", task.0))
            .collect();
        tasks.retain(|task| !held_paths.contains(&task.path()));
        Ok(tasks)
    }
}

#[allow(clippy::too_many_arguments)]
async fn merge_divergent_ref(
    code_checkout: &Path,
    common_git_dir: &Path,
    options: &FolderSyncOptions<'_>,
    sync_ref: &str,
    sync_tip: &mut String,
    incoming: &str,
    local_basis: &directory::FolderBasis,
    local_memories: bool,
    incoming_memories: bool,
    merge_basis: MergeBasis<'_>,
    recorded: Option<&FolderSource>,
    preview: Option<AdmittedMerge>,
    opening: &ConflictOpening,
    validate_merge_memories: &impl Fn(&str, &str, &str) -> Result<()>,
    admit_and_publish_merge: &mut impl FnMut(
        &str,
        &str,
        bool,
        bool,
    ) -> std::result::Result<
        Vec<TaskSyncTaskResult>,
        MergeDryRunFailure,
    >,
) -> Result<Vec<TaskSyncTaskResult>> {
    let local = sync_tip.clone();
    let replay = matches!(merge_basis, MergeBasis::Replay(_));
    // Use only the incoming side for pending restorations, including on
    // retry after an interrupted export. This scratch tree is never
    // published. Both the final commit and the SQLite fence use the real
    // private parent, whose graph includes the previously agreed versions.
    let scratch;
    let operand = if let MergeBasis::Pending(_, ids, _) = merge_basis
        && !ids.is_empty()
    {
        scratch = pending_operand(code_checkout, common_git_dir, sync_tip, ids).await?;
        scratch.as_str()
    } else {
        local.as_str()
    };
    let take_incoming_envelope = incoming_memories && !local_memories;
    let DataMerge {
        tree_result,
        shallow_bytes,
        bases,
        incremental_bounds,
    } = {
        #[cfg(test)]
        let _phase = crate::task_sync::folder_counts::GitPhase::preparation();
        compute_data_merge(
            code_checkout,
            common_git_dir,
            &local_basis.project_id,
            options.branch,
            operand,
            incoming,
            recorded.map_or(MergeHistory::Current, MergeHistory::RecordedTaskBasis),
        )
        .await?
    };
    let mut parts = tree_result.stdout.split(|byte| *byte == 0);
    // Until SQLite catches up, the private tip is not a valid basis for
    // another editable resolution. Keep any existing plan and pins intact.
    let replay_error = || ReplayRefusal {
        local: local.clone(),
        incoming: incoming.to_owned(),
    };
    let validation_conflict = |error: anyhow::Error, resolved_envelope_tree: Option<String>| {
        let comparison_base = &bases[0];
        let multiple_bases = bases.len() > 1;
        let local = &local;
        let shallow_bytes = shallow_bytes.as_deref();
        let replay_error = &replay_error;
        async move {
            if replay {
                return Err(replay_error().into());
            }
            // Compare the same inputs as the isolated merge. The private
            // parent can carry temporary copies of pending restorations.
            let paths = changed_task_paths(code_checkout, operand, incoming)?;
            let tasks = git::GitTaskConflict::validation_inputs(
                code_checkout,
                &local_basis.project_id,
                comparison_base,
                operand,
                incoming,
                &paths,
                error
                    .downcast_ref::<CompletionImportRefusal>()
                    .map(|r| r.task),
            )?;
            let mut conflicted_paths = tasks
                .iter()
                .map(git::GitTaskConflict::path)
                .collect::<Vec<_>>();
            if resolved_envelope_tree.is_some() && !error.is::<CompletionImportRefusal>() {
                conflicted_paths.push(".engram/project.json".to_owned());
            }
            let detail = if multiple_bases && !tasks.is_empty() {
                format!(
                    "{error:#}. Task comparison uses {comparison_base}, one of multiple common ancestors"
                )
            } else {
                format!("{error:#}")
            };
            let opened = open_isolated_conflict(
                code_checkout,
                common_git_dir,
                &local_basis.project_id,
                options,
                sync_ref,
                local,
                operand,
                None,
                incoming,
                local_basis.profile.include_notes,
                local_memories || incoming_memories,
                conflicted_paths,
                Some(comparison_base),
                Some(ConflictValidation {
                    error: &error,
                    tasks: &tasks,
                    resolved_envelope_tree: resolved_envelope_tree.as_deref(),
                }),
                opening,
                shallow_bytes,
            )
            .await?;
            Err(FolderGitConflict {
                state: opened.state,
                prior_imports: CommittedSyncImports::default(),
                tasks,
                validation_detail: Some(detail),
            }
            .into())
        }
    };
    let mut admit_merge = |tree: &str, merged_commit: &str| {
        #[cfg(test)]
        let _phase = crate::task_sync::folder_counts::GitPhase::admission();
        let required = local_memories || incoming_memories;
        let incremental = incremental_bounds
            && recorded.is_some_and(|source| {
                git::task_merge_delta(
                    code_checkout,
                    &local_basis.project_id,
                    source,
                    merged_commit,
                )
                .is_ok()
            });
        let admitted = if let Some(proof) = &preview
            && proof.local == local
            && proof.incoming == incoming
            && proof.tree == tree
            && (!required || proof.memories)
        {
            check_commit_in(code_checkout, merged_commit).map(|()| proof.memories)
        } else if incremental {
            // The exact operands were bounded before merge-tree. Validate
            // the result's bytes here; the fenced delta importer validates
            // the changed documents, escalating graph changes to full admission.
            Ok(false)
        } else {
            admit_sync_candidate_commit(
                code_checkout,
                &local_basis.project_id,
                merged_commit,
                local_basis.profile.include_notes,
                required,
            )
            .map(|b| b.memory_capable)
        };
        let include_memories = admitted.map_err(MergeDryRunFailure::Other)?;
        if include_memories {
            validate_merge_memories(&local, incoming, merged_commit)
                .map_err(classify_merge_admission_error)?;
        }
        admit_and_publish_merge(&local, merged_commit, include_memories, incremental)
    };
    if tree_result.status.success() {
        let merged_tree = ordinary::oid(
            parts
                .next()
                .context("Git merge-tree returned no tree OID")?,
        )?;
        let merged_commit = commit_tree_in(
            code_checkout,
            &merged_tree,
            &[&local, incoming],
            "Merge shared project task data",
        )
        .await?;
        let admitted = admit_merge(&merged_tree, &merged_commit);
        match admitted {
            Ok(imported_held) => {
                *sync_tip = merged_commit;
                return Ok(imported_held);
            }
            Err(MergeDryRunFailure::HoldOnly(err)) => return Err(err),
            Err(MergeDryRunFailure::Other(validation_err)) => {
                admit_tree_structure_and_bounds_in(code_checkout, &merged_tree, true)?;
                return validation_conflict(validation_err, None).await;
            }
        }
    }
    ensure!(
        tree_result.status.code() == Some(1),
        "Git data merge-tree failed (status: {}); inspect repository state",
        tree_result.status
    );
    let merged_tree = ordinary::oid(
        parts
            .next()
            .context("Git merge-tree returned no tree OID on conflict")?,
    )?;
    let mut conflicted = Vec::new();
    for entry in parts.by_ref() {
        if entry.is_empty() {
            break;
        }
        conflicted.push(entry);
    }
    if only_envelope_content_conflict(&conflicted, &mut parts) {
        let envelope_commit = if take_incoming_envelope {
            incoming
        } else {
            &local
        };
        let admin_dir = sync_admin_dir(common_git_dir)?;
        let resolved_tree =
            replace_tree_envelope_in(code_checkout, &admin_dir, &merged_tree, envelope_commit)
                .await?;
        let merged_commit = commit_tree_in(
            code_checkout,
            &resolved_tree,
            &[&local, incoming],
            "Merge shared project task data",
        )
        .await?;
        let admitted = admit_merge(&resolved_tree, &merged_commit);
        match admitted {
            Ok(imported_held) => {
                *sync_tip = merged_commit;
                return Ok(imported_held);
            }
            Err(MergeDryRunFailure::HoldOnly(err)) => return Err(err),
            Err(MergeDryRunFailure::Other(validation_err)) => {
                admit_tree_structure_and_bounds_in(code_checkout, &merged_tree, true)?;
                return validation_conflict(validation_err, Some(resolved_tree)).await;
            }
        }
    }

    ensure!(!replay, replay_error());
    // Genuine conflict: verify merged tree bounds before staging, revalidate
    // the live sync ref after preparation queries, then materialize editable
    // conflict files in an isolated directory pinned to exact `local`, never
    // writing to any shared checkout.
    admit_tree_structure_and_bounds_in(code_checkout, &merged_tree, true)?;
    let conflicted_paths = parse_merge_tree_conflicted_paths(&tree_result.stdout);
    let opened = open_isolated_conflict(
        code_checkout,
        common_git_dir,
        &local_basis.project_id,
        options,
        sync_ref,
        &local,
        operand,
        None,
        incoming,
        local_basis.profile.include_notes,
        local_memories || incoming_memories,
        conflicted_paths,
        None,
        None,
        opening,
        shallow_bytes.as_deref(),
    )
    .await?;
    Err(FolderGitConflict {
        state: opened.state,
        prior_imports: CommittedSyncImports::default(),
        tasks: opened.tasks,
        validation_detail: None,
    }
    .into())
}

// Only these exact Git records authorize the ordinary retry. Keep the
// diagnostic independent of any text supplied by the server.
fn retryable_push_cause(detail: &str) -> Option<&'static str> {
    match detail {
        "[rejected] (fetch first)" => Some("local Git rejected the push and requested a fetch"),
        "[rejected] (non-fast-forward)" => Some("local Git rejected a non-fast-forward push"),
        "[remote rejected] (failed to update ref)" => {
            Some("the remote rejected the push because it could not update the ref")
        }
        _ => None,
    }
}

fn is_retryable_push_rejection(text: &str, spec: &str) -> bool {
    let rejection = format!("!\t{spec}\t");
    text.lines().any(|line| {
        line.strip_prefix(rejection.as_str())
            .and_then(retryable_push_cause)
            .is_some()
    })
}

// Git push matches a ref name before trying an object expression. A
// branch or tag can be named after the full OID, but cannot contain '^'.
// Use the same expression for dispatch and porcelain receipt matching.
fn sync_push_refspec(commit: &str, branch: &str) -> String {
    format!("{commit}^{{commit}}:refs/heads/{branch}")
}

fn push_command(
    code_checkout: &Path,
    route: &Route<'_>,
    spec: &str,
    expected: Option<&str>,
) -> ordinary::NetworkCommand {
    let mut args = Vec::new();
    if expected.is_some() {
        // Strict dispatch must clear even options added to Git config
        // between destination validation and process creation.
        args.extend(["-c", "push.pushOption="]);
    }
    args.extend([
        "push",
        "--porcelain",
        "--no-follow-tags",
        "--recurse-submodules=no",
    ]);
    args.extend(expected);
    args.push("--");
    route.network(code_checkout, &args, &[spec])
}

async fn push(
    code_checkout: &Path,
    remote: &str,
    branch: &str,
    local: &str,
    deferred: Option<&mut DeferredReport>,
) -> Result<bool> {
    let remote_ref = format!("refs/heads/{branch}");
    let spec = sync_push_refspec(local, branch);
    let command = push_command(code_checkout, &Route::new(remote, None), &spec, None);
    let action = "push the data branch";
    let (output, attempt) = if let Some(report) = deferred {
        let dispatch = ordinary::dispatch_network(command, action, |launch| {
            launch()?;
            report.pending_candidate = None;
            report.attempts.push(DeferredPush {
                commit: local.to_owned(),
                publication: "unknown",
            });
            Ok(())
        })?;
        (dispatch.finish().await?, report.attempts.last_mut())
    } else {
        (ordinary::run_network(command, action).await?, None)
    };
    if output.status.success() {
        if let Some(attempt) = attempt {
            attempt.publication = "pushed";
        }
        return Ok(true);
    }
    let text = std::str::from_utf8(&output.stdout)?;
    if let Some(attempt) = attempt
        && let Ok((_, _, Some(_))) = publication::push_record(text, &spec, output.status.code())
    {
        attempt.publication = "rejected";
    }
    if output.status.code() == Some(1) && is_retryable_push_rejection(text, &spec) {
        return Ok(false);
    }
    bail!("Git could not push {local} to {remote} {remote_ref}; your local commit is preserved")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_sync::data_worktree::{BEFORE_SYNC_REF_CAS, cas_update_ref};
    use crate::work_service::AbortConflictMode;
    use crate::work_service::task_sync_conflict::{
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP, AFTER_EXPORT_CAS_BEFORE_CONFIRM,
        AFTER_EXPORT_CONFIRM_BEFORE_IMPORT, AFTER_PUSH_REJECTION, BEFORE_DIVERGENT_MERGE_ADMIT,
        BEFORE_EXPORT_PUBLISH, BEFORE_REF_IMPORT_SQLITE_LOCK,
    };
    use crate::work_service::task_sync_folder_counts::{Exchange, run};
    use std::path::PathBuf;

    #[test]
    fn completion_refusal_selects_the_blocking_field_and_counts_other_unapplied_tasks() {
        let row = |status, reason: &str, detail: &str| TaskSyncTaskResult {
            task: WorkId(uuid::Uuid::now_v7()),
            status,
            reason: Some(reason.into()),
            detail: Some(detail.into()),
        };
        let unrelated = row(TaskSyncTaskStatus::Refused, "unsupported_fields", "kind");
        let completion = row(
            TaskSyncTaskStatus::Refused,
            "unsupported_fields",
            "kind, completion",
        );
        let held = row(TaskSyncTaskStatus::Held, "active_run", "");
        let applied = row(TaskSyncTaskStatus::Applied, "", "");
        let tasks = [unrelated, completion, held, applied];
        let generic_reason = "the first admission error concerned a memory".to_owned();
        let error = completion_admission_error(
            CompletionImportStage::FastForward,
            &[&tasks[0], &tasks[1]],
            &tasks,
            generic_reason.clone(),
        );
        let refusal = error.downcast_ref::<CompletionImportRefusal>().unwrap();
        assert_eq!(refusal.task, tasks[1].task);
        assert_eq!(refusal.other_unapplied_tasks, 2);
        assert_eq!(error.to_string(), generic_reason);

        let error = completion_admission_error(
            CompletionImportStage::FastForward,
            &[&tasks[0]],
            &tasks,
            generic_reason.clone(),
        );
        assert!(error.downcast_ref::<CompletionImportRefusal>().is_none());
        assert_eq!(error.to_string(), generic_reason);
    }

    #[test]
    fn explicit_completion_choice_old_git_keeps_fast_forward_refusal() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let mut task = exchange.tree.tasks[0].clone();
        task.lifecycle = crate::WorkLifecycle::Completed;
        let at = Utc::now();
        let publish = |base: &str, actor: &str| {
            let mut doc = task.clone();
            doc.completion = Some(crate::task_sync::SharedCompletion {
                actor: crate::task_sync::SharedActor {
                    actor_id: actor.into(),
                    actor_kind: "test_agent".into(),
                },
                completed_at: at,
                summary: "Private summary".into(),
            });
            let path = format!("tasks/{}.json", doc.id.0);
            commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/engram-data",
                base,
                &[base],
                "Publish completion",
                &[(path, Some(crate::task_sync::pretty(&doc).unwrap()))].into(),
            )
        };
        let local = publish(&seed, "first");
        let sync = |output| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder_with_comparisons(
                &marker,
                &sync_options(),
                |_| {},
                output,
            ))
        };
        assert_eq!(sync(None).unwrap().local_head, local);
        publish(&local, "second");
        let mut private = TaskComparisonOutput::new(exchange.code().join("private-completion"));
        for output in [None, Some(&mut private)] {
            NEXT_SYNC_GIT_VERSION.set(Some(b"git version 2.42.9\n"));
            let error = sync(output).unwrap_err();
            let refusal = error
                .downcast_ref::<CompletionImportRefusal>()
                .unwrap_or_else(|| panic!("{error:#}"));
            assert_eq!(refusal.task, task.id);
            assert!(matches!(refusal.stage, CompletionImportStage::FastForward));
            assert_eq!(refusal.other_unapplied_tasks, 0);
            let hint = CompletionImportRefusal::git_upgrade_hint(&error).unwrap();
            assert!(hint.contains("Git 2.43"));
            assert!(!hint.contains("Private summary"));
            assert_eq!(
                git_text(
                    exchange.code(),
                    &["rev-parse", "refs/engram/data/engram-data"]
                ),
                local
            );
        }
    }

    async fn build_tree_from_admitted_paths(
        repo: &Path,
        common_dir: &Path,
        base: Option<&str>,
        paths: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<String> {
        let confined = crate::task_sync::data_worktree::ConfinedDir::open(common_dir)?;
        super::build_tree_from_admitted_paths(repo, &confined, base, paths).await
    }

    fn git_text(dir: &Path, args: &[&str]) -> String {
        String::from_utf8(run(dir, args)).unwrap().trim().to_owned()
    }

    fn git_push(dir: &Path, args: &[&str]) {
        let mut command = ordinary::network(dir, args).into_command();
        command
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("absent-global-config"));
        sync_runtime()
            .block_on(ordinary::checked_unbounded_local(
                command,
                "push test fixture",
            ))
            .unwrap();
    }

    fn sync_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn open_peer_service(
        root: &Path,
        project_id: &crate::ProjectId,
        name: &str,
        initial_data: &DataWorktree,
    ) -> LocalWorkService {
        let database = crate::project_database_path(&root.join(name), project_id);
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        drop(crate::SqliteStore::open(&database).unwrap());
        crate::task_sync::settings::set(
            &database,
            project_id,
            crate::task_sync::settings::Action::Enable,
            Some("fixture: explicit task sync opt-in for peer store"),
            name,
            name,
            Utc::now(),
        )
        .unwrap();
        let service = LocalWorkService::new(
            database,
            project_id.clone(),
            name.to_owned(),
            crate::SessionId(name.to_owned()),
            None,
        );
        let receipt = service
            .import_task_sync_data_folder(
                initial_data,
                Some(&directory::DestinationBasis::Empty),
                false,
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(receipt.route, "enrol");
        service
    }

    struct SyncExchangeSeed {
        size: usize,
        snapshot: crate::test_support::DirSnapshot,
        remote_url: String,
        head: String,
        enrolled_db_bytes: Vec<u8>,
    }

    #[derive(Clone, Copy)]
    enum SeedMode {
        Unmigrated,
        MigratedTaskOnly,
        MigratedWithMemories,
    }

    fn git_config_path(path: &Path) -> String {
        let plain = git::plain_path(path).unwrap();
        let text = plain.to_string_lossy();
        #[cfg(windows)]
        {
            text.replace('\\', "/")
        }
        #[cfg(not(windows))]
        {
            text.into_owned()
        }
    }

    fn relink_data_worktree(code: &Path) {
        let data = code.join(".engram-data");
        let gitfile = std::fs::read_to_string(data.join(".git")).unwrap();
        let admin_name = Path::new(gitfile.trim().strip_prefix("gitdir:").unwrap().trim())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let code_path = git_config_path(code);
        let data_path = git_config_path(&data);
        std::fs::write(
            data.join(".git"),
            format!("gitdir: {code_path}/.git/worktrees/{admin_name}\n"),
        )
        .unwrap();
        std::fs::write(
            code.join(format!(".git/worktrees/{admin_name}/gitdir")),
            format!("{data_path}/.git\n"),
        )
        .unwrap();
    }

    fn retarget_origin_remote(code: &Path, seed_remote_url: &str, remote: &Path) {
        let config_path = code.join(".git/config");
        let config = std::fs::read_to_string(&config_path).unwrap();
        let count = config.matches(seed_remote_url).count();
        assert_eq!(
            count, 1,
            "expected exactly one origin remote URL occurrence in seed config"
        );
        let updated = config.replacen(seed_remote_url, &git_config_path(remote), 1);
        std::fs::write(&config_path, updated).unwrap();
    }

    fn copy_dir_recursive(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            let dest_path = dst.join(entry.file_name());
            if file_type.is_dir() {
                copy_dir_recursive(&entry.path(), &dest_path);
            } else if file_type.is_file() {
                std::fs::copy(entry.path(), dest_path).unwrap();
            }
        }
    }

    fn add_remote_config(code: &Path, name: &str, remote: &Path) {
        let config_path = code.join(".git/config");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        let url = git_config_path(remote);
        let _ = std::fmt::Write::write_fmt(
            &mut config,
            format_args!(
                "\n[remote \"{name}\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/{name}/*\n"
            ),
        );
        std::fs::write(&config_path, config).unwrap();
    }

    fn assert_seed_root_refs_confined(root: &Path, rel: &Path, seed_name: &[u8]) {
        let current = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let child_rel = rel.join(entry.file_name());
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                assert_seed_root_refs_confined(root, &child_rel, seed_name);
            } else if file_type.is_file() {
                let normalized = child_rel.to_string_lossy().replace('\\', "/");
                if normalized == "code/.git/config"
                    || normalized == "code/.engram-data/.git"
                    || (normalized.starts_with("code/.git/worktrees/")
                        && normalized.ends_with("/gitdir"))
                {
                    continue;
                }
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    !bytes.windows(seed_name.len()).any(|w| w == seed_name),
                    "unexpected seed path reference in {normalized}"
                );
            }
        }
    }

    fn build_sync_seed(size: usize, mode: SeedMode) -> SyncExchangeSeed {
        let (exchange, marker, remote, remote_url, initial_head) = match mode {
            SeedMode::Unmigrated => {
                let exchange = Exchange::new(size);
                let code = exchange.code().to_path_buf();
                let marker = code.join(".engram-project");
                std::fs::write(&marker, &exchange.tree.project.project_id.0).unwrap();
                let remote = code.parent().unwrap().join("remote.git");
                std::fs::create_dir_all(&remote).unwrap();
                run(&remote, &["init", "--bare", "--template="]);
                let remote_url = git_config_path(&remote);
                run(&code, &["remote", "add", "origin", &remote_url]);
                git_push(
                    &exchange.checkout,
                    &["push", "origin", "HEAD:refs/heads/engram-data"],
                );
                let head = exchange.data().head_commit().unwrap().to_owned();
                (exchange, marker, remote, remote_url, head)
            }
            SeedMode::MigratedTaskOnly | SeedMode::MigratedWithMemories => {
                let (exchange, marker, remote, head) = setup_sync_exchange_with_head(size);
                let remote_url = git_config_path(&remote);
                (exchange, marker, remote, remote_url, head)
            }
        };
        let _ = remote;
        let head = match mode {
            SeedMode::Unmigrated => initial_head,
            SeedMode::MigratedTaskOnly => {
                let mut opts = sync_options();
                opts.no_push = false;
                sync_runtime()
                    .block_on(exchange.a.service.sync_task_folder(&marker, &opts, |_| {}))
                    .unwrap()
                    .local_head
            }
            SeedMode::MigratedWithMemories => {
                let mut opts = sync_options();
                opts.include_memories = true;
                opts.no_push = false;
                sync_runtime()
                    .block_on(exchange.a.service.sync_task_folder(&marker, &opts, |_| {}))
                    .unwrap()
                    .local_head
            }
        };
        let db_path = exchange.a.database().to_path_buf();
        let seed_home = exchange.into_home();
        assert!(
            !db_path.with_file_name("engram.db-wal").exists()
                && !db_path.with_file_name("engram.db-shm").exists(),
            "seed SQLite database must be cleanly closed before snapshotting"
        );
        let enrolled_db_bytes = std::fs::read(&db_path).unwrap();
        let seed_name = seed_home
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .as_bytes();
        assert_seed_root_refs_confined(seed_home.path(), Path::new(""), seed_name);
        let snapshot = crate::test_support::DirSnapshot::capture(seed_home.path());
        SyncExchangeSeed {
            size,
            snapshot,
            remote_url,
            head,
            enrolled_db_bytes,
        }
    }

    fn unmigrated_seed_2() -> &'static SyncExchangeSeed {
        static SEED_2: std::sync::OnceLock<SyncExchangeSeed> = std::sync::OnceLock::new();
        SEED_2.get_or_init(|| build_sync_seed(2, SeedMode::Unmigrated))
    }

    fn open_seeded_peer_service(
        root: &Path,
        project_id: &crate::ProjectId,
        name: &str,
    ) -> LocalWorkService {
        let database = crate::project_database_path(&root.join(name), project_id);
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        std::fs::write(&database, &unmigrated_seed_2().enrolled_db_bytes).unwrap();
        crate::task_sync::settings::set(
            &database,
            project_id,
            crate::task_sync::settings::Action::Enable,
            Some("fixture: explicit task sync opt-in for peer store"),
            name,
            name,
            Utc::now(),
        )
        .unwrap();
        LocalWorkService::new(
            database,
            project_id.clone(),
            name.to_owned(),
            crate::SessionId(name.to_owned()),
            None,
        )
    }

    fn next_fixture_commit_ts() -> u64 {
        static TS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_700_000_000);
        TS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    struct FixtureBatch {
        script: Vec<u8>,
        next_mark: usize,
        last_ref: String,
    }

    impl FixtureBatch {
        fn new() -> Self {
            Self {
                script: Vec::new(),
                next_mark: 1,
                last_ref: "refs/engram/fixture-tmp".to_owned(),
            }
        }

        fn commit_at_ref(
            &mut self,
            target_ref: &str,
            base: &str,
            parents: &[&str],
            message: &str,
            paths: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
        ) -> String {
            assert!(!parents.is_empty() && parents[0] == base);
            let mark = self.next_mark;
            self.next_mark += 1;
            self.last_ref = target_ref.to_owned();
            let ts = next_fixture_commit_ts();
            self.script
                .extend_from_slice(format!("commit {target_ref}\nmark :{mark}\n").as_bytes());
            self.script.extend_from_slice(
                format!("author Engram task sync <task-sync@engram.invalid> {ts} +0000\n")
                    .as_bytes(),
            );
            self.script.extend_from_slice(
                format!("committer Engram task sync <task-sync@engram.invalid> {ts} +0000\n")
                    .as_bytes(),
            );
            self.script
                .extend_from_slice(format!("data {}\n", message.len()).as_bytes());
            self.script.extend_from_slice(message.as_bytes());
            self.script.push(b'\n');
            self.script
                .extend_from_slice(format!("from {base}\n").as_bytes());
            for parent in &parents[1..] {
                self.script
                    .extend_from_slice(format!("merge {parent}\n").as_bytes());
            }
            for (relative, content) in paths {
                assert!(!relative.contains([' ', '"', '\n', '\r']));
                match content {
                    Some(bytes) => {
                        self.script.extend_from_slice(
                            format!("M 100644 inline .engram/{relative}\ndata {}\n", bytes.len())
                                .as_bytes(),
                        );
                        self.script.extend_from_slice(bytes);
                        self.script.push(b'\n');
                    }
                    None => {
                        self.script
                            .extend_from_slice(format!("D .engram/{relative}\n").as_bytes());
                    }
                }
            }
            format!(":{mark}")
        }

        fn commit(
            &mut self,
            base: &str,
            parents: &[&str],
            message: &str,
            paths: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
        ) -> String {
            self.commit_at_ref("refs/engram/fixture-tmp", base, parents, message, paths)
        }

        fn finish(mut self, repo: &Path, cleanup_common_dir: Option<&Path>) -> Vec<String> {
            let count = self.next_mark - 1;
            for mark in 1..=count {
                self.script
                    .extend_from_slice(format!("get-mark :{mark}\n").as_bytes());
            }
            self.script.extend_from_slice(b"done\n");
            let cmd = git::command(repo, &["fast-import", "--force", "--quiet", "--done"]);
            let out = sync_runtime()
                .block_on(ordinary::checked_with_stdin(
                    cmd,
                    &self.script,
                    "commit fixture batch",
                ))
                .unwrap();
            if let Some(common_dir) = cleanup_common_dir {
                let _ = std::fs::remove_file(common_dir.join("refs/engram/fixture-tmp"));
            }
            let text = std::str::from_utf8(&out).unwrap();
            let oids: Vec<String> = text
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| ordinary::oid(line.as_bytes()).unwrap())
                .collect();
            assert_eq!(oids.len(), count);
            oids
        }
    }

    fn commit_fixture_paths(
        repo: &Path,
        common_dir: &Path,
        base: &str,
        parents: &[&str],
        message: &str,
        paths: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
    ) -> String {
        let mut batch = FixtureBatch::new();
        batch.commit(base, parents, message, paths);
        batch.finish(repo, Some(common_dir)).pop().unwrap()
    }

    fn commit_fixture_paths_at_ref(
        repo: &Path,
        target_ref: &str,
        base: &str,
        parents: &[&str],
        message: &str,
        paths: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
    ) -> String {
        let mut batch = FixtureBatch::new();
        batch.commit_at_ref(target_ref, base, parents, message, paths);
        batch.finish(repo, None).pop().unwrap()
    }

    fn materialize_sync_seed(seed: &SyncExchangeSeed) -> (Exchange, PathBuf, PathBuf, String) {
        let home = crate::test_support::temp_home().unwrap();
        let root = home.path();
        seed.snapshot.materialize(root);
        let code = root.join("code");
        let marker = code.join(".engram-project");
        let remote = root.join("remote.git");
        relink_data_worktree(&code);
        retarget_origin_remote(&code, &seed.remote_url, &remote);
        (
            Exchange::from_materialized(home, seed.size),
            marker,
            remote,
            seed.head.clone(),
        )
    }

    fn setup_sync_exchange_with_head(size: usize) -> (Exchange, PathBuf, PathBuf, String) {
        match size {
            2 => materialize_sync_seed(unmigrated_seed_2()),
            3 => {
                static SEED_3: std::sync::OnceLock<SyncExchangeSeed> = std::sync::OnceLock::new();
                materialize_sync_seed(
                    SEED_3.get_or_init(|| build_sync_seed(3, SeedMode::Unmigrated)),
                )
            }
            other => panic!("unsupported seeded sync exchange size: {other}"),
        }
    }

    fn setup_sync_exchange() -> (Exchange, PathBuf, PathBuf) {
        let (exchange, marker, remote, _) = setup_sync_exchange_with_head(2);
        (exchange, marker, remote)
    }

    fn setup_migrated_sync_exchange() -> (Exchange, PathBuf, PathBuf, String) {
        static SEED: std::sync::OnceLock<SyncExchangeSeed> = std::sync::OnceLock::new();
        materialize_sync_seed(SEED.get_or_init(|| build_sync_seed(2, SeedMode::MigratedTaskOnly)))
    }

    fn setup_memory_sync_exchange() -> (Exchange, PathBuf, PathBuf, String) {
        static SEED: std::sync::OnceLock<SyncExchangeSeed> = std::sync::OnceLock::new();
        materialize_sync_seed(
            SEED.get_or_init(|| build_sync_seed(2, SeedMode::MigratedWithMemories)),
        )
    }

    fn sync_options() -> FolderSyncOptions<'static> {
        FolderSyncOptions {
            remote: "origin",
            branch: "engram-data",
            origin_machine: None,
            no_push: true,
            require_full_apply: false,
            include_memories: false,
            conflict_action: SyncConflictAction::None,
        }
    }

    #[test]
    #[ignore = "counts Git work at project scale"]
    fn root_delta_scale_divergent_merge_metadata() {
        use crate::task_sync::exchange::test_support::DisableWallClockDeadlines;
        use crate::task_sync::folder_counts;

        let _no_wall_clock_deadlines = DisableWallClockDeadlines::enter();
        let mut small = None;
        for size in [200, 2_000] {
            let (exchange, peer) = Exchange::with_peer(size);
            let code = exchange.code();
            let marker = code.join(".engram-project");
            std::fs::write(&marker, &exchange.tree.project.project_id.0).unwrap();
            let remote = exchange.root().join("remote.git");
            std::fs::create_dir(&remote).unwrap();
            run(&remote, &["init", "--bare", "--template="]);
            let remote_url = git_config_path(&remote);
            run(code, &["remote", "add", "origin", &remote_url]);
            run(code, &["config", "fetch.unpackLimit", "1"]);
            git_push(
                &exchange.checkout,
                &["push", "origin", "HEAD:refs/heads/engram-data"],
            );
            let peer_code = exchange.root().join("peer-code");
            copy_dir_recursive(code, &peer_code);
            relink_data_worktree(&peer_code);
            let peer_marker = peer_code.join(".engram-project");
            let runtime = sync_runtime();
            let sync =
                |service: &LocalWorkService, marker: &Path, options: &FolderSyncOptions<'_>| {
                    runtime.block_on(service.sync_task_folder(marker, options, |_| {}))
                };
            let prepare = sync_options();
            let mut publish = sync_options();
            publish.no_push = false;
            let local = &exchange.a.service;
            let other = &peer.service;
            let basis = sync(local, &marker, &prepare).unwrap().local_head;
            assert_eq!(
                sync(other, &peer_marker, &prepare).unwrap().local_head,
                basis
            );
            let ids = exchange.ids();
            exchange.a.rename(&ids[..1], "edited locally");
            let local_tip = sync(local, &marker, &prepare).unwrap().local_head;
            peer.rename(&ids[1..2], "edited remotely");
            let incoming = sync(other, &peer_marker, &publish).unwrap().local_head;
            assert_ne!(local_tip, basis);
            assert_ne!(incoming, basis);
            assert_ne!(local_tip, incoming);
            run(code, &["repack", "-ad"]);
            run(&remote, &["repack", "-ad"]);
            assert!(
                git_text(code, &["count-objects", "-v"])
                    .lines()
                    .any(|line| line.starts_with("in-pack: ") && line != "in-pack: 0")
            );

            folder_counts::start_git();
            let result = sync(local, &marker, &publish);
            let [preparation, admission] = folder_counts::finish_git();
            let merged = result.unwrap();
            assert_eq!(
                git_text(code, &["show", "-s", "--format=%P", &merged.local_head]),
                format!("{local_tip} {incoming}")
            );
            assert_eq!(
                sync(other, &peer_marker, &publish).unwrap().local_head,
                merged.local_head
            );
            for host in [&exchange.a, &peer] {
                assert_eq!(host.title(ids[0]), "task 0 edited locally");
                assert_eq!(host.title(ids[1]), "task 1 edited remotely");
            }
            eprintln!("tasks={size} preparation={preparation:?} admission={admission:?}");
            let counts = [
                preparation.task_entries,
                preparation.object_metadata,
                admission.task_entries,
                admission.object_metadata,
            ];
            assert!(
                counts.into_iter().all(|count| (1..200).contains(&count)),
                "a full task pass or missing observation at size {size}: {counts:?}"
            );
            if let Some(small) = small {
                assert_eq!(counts, small, "unrelated tasks increased Git work");
            } else {
                small = Some(counts);
            }

            if size == 200 {
                exchange.a.rename(&ids[..1], "competing local edit");
                let local_tip = sync(local, &marker, &prepare).unwrap().local_head;
                peer.rename(&ids[..1], "competing remote edit");
                let incoming = sync(other, &peer_marker, &publish).unwrap().local_head;
                let error = sync(local, &marker, &publish).unwrap_err();
                let conflict = error.downcast_ref::<FolderGitConflict>().unwrap();
                let path = format!(".engram/tasks/{}.json", ids[0].0);
                let chosen = read_task_doc(code, &incoming, ids[0]);
                std::fs::write(
                    conflict.conflict_worktree().join(path),
                    crate::task_sync::pretty(&chosen).unwrap(),
                )
                .unwrap();
                std::fs::write(
                    conflict.conflict_worktree().join(".engram/project.json"),
                    run(
                        code,
                        &["show", &format!("{local_tip}:.engram/project.json")],
                    ),
                )
                .unwrap();
                let mut resolve = sync_options();
                resolve.no_push = false;
                resolve.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
                sync(local, &marker, &resolve).unwrap();
                sync(other, &peer_marker, &publish).unwrap();
                assert_eq!(exchange.a.title(ids[0]), chosen.title);
                assert_eq!(peer.title(ids[0]), chosen.title);
            }
        }
    }

    fn read_task_doc(repo: &Path, commit: &str, id: WorkId) -> crate::task_sync::TaskDocument {
        let raw = git_text(
            repo,
            &["show", &format!("{commit}:.engram/tasks/{}.json", id.0)],
        );
        crate::task_sync::parse(raw.as_bytes()).unwrap()
    }

    #[test]
    fn sync_ref_never_mutates_attached_checkout_during_export_ff_merge_or_conflict() {
        let (exchange, marker, remote, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // First sync migrates `refs/heads/engram-data` -> `refs/engram/data/engram-data`.
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(initial.local_head, seed);

        // Now dirty the attached `.engram-data` checkout with an unrelated edit,
        // a staged index change, AND an open MERGE_HEAD.
        let tree_oid = git_text(&exchange.checkout, &["rev-parse", "HEAD^{tree}"]);
        let empty_peer = git_text(
            &exchange.checkout,
            &[
                "commit-tree",
                "--no-gpg-sign",
                &tree_oid,
                "-p",
                &seed,
                "-m",
                "Empty peer merge in shared checkout",
            ],
        );
        run(
            &exchange.checkout,
            &["merge", "--no-ff", "--no-commit", &empty_peer],
        );
        let gitignore_path = exchange.checkout.join(".engram/.gitignore");
        std::fs::write(
            &gitignore_path,
            "# local operator edit in shared checkout\n",
        )
        .unwrap();
        let git_dir = exchange.data().git_directory.clone();
        let index_snapshot = std::fs::read(git_dir.join("index")).unwrap();
        let merge_head_snapshot = std::fs::read_to_string(git_dir.join("MERGE_HEAD")).unwrap();

        // 1. Ref-only export succeeds and leaves the attached checkout untouched.
        exchange.a.rename(&ids[..1], "ref-only export");
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let exported = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(exported.pushed);
        assert_ne!(exported.local_head, seed);
        assert_eq!(
            git_text(&exchange.checkout, &["rev-parse", "HEAD"]),
            seed,
            "shared checkout HEAD must never move"
        );
        assert_eq!(
            std::fs::read(git_dir.join("index")).unwrap(),
            index_snapshot,
            "shared checkout index must never change"
        );
        assert_eq!(
            std::fs::read_to_string(git_dir.join("MERGE_HEAD")).unwrap(),
            merge_head_snapshot,
            "shared checkout MERGE_HEAD must never change"
        );
        assert_eq!(
            std::fs::read_to_string(&gitignore_path).unwrap(),
            "# local operator edit in shared checkout\n"
        );

        // 2. Fast-forward from remote succeeds without touching shared checkout.
        let task1_blob = git_text(
            &code,
            &[
                "show",
                &format!("{}:.engram/tasks/{}.json", exported.local_head, ids[1].0),
            ],
        );
        let mut remote_doc: crate::task_sync::TaskDocument =
            crate::task_sync::parse(task1_blob.as_bytes()).unwrap();
        remote_doc.title = "Remote FF title".into();
        let mut ff_paths = std::collections::BTreeMap::new();
        ff_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&remote_doc).unwrap()),
        );
        let common_dir = resolve_sync_repository(&marker, &exchange.tree.project.project_id)
            .unwrap()
            .1;
        let ff_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&exported.local_head),
                &ff_paths,
            ))
            .unwrap();
        let ff_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &ff_tree,
                &[&exported.local_head],
                "Remote FF commit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{ff_commit}:refs/heads/engram-data"),
            ],
        );
        let pulled = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(pulled.local_head, ff_commit);
        assert_eq!(exchange.a.title(ids[1]), "Remote FF title");
        assert_eq!(
            std::fs::read(git_dir.join("index")).unwrap(),
            index_snapshot
        );

        // 3. Genuine conflict opens isolated worktree without touching shared checkout.
        let mut peer_conflict = remote_doc.clone();
        peer_conflict.title = "Remote conflicting edit".into();
        let mut conflict_paths = std::collections::BTreeMap::new();
        conflict_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_conflict).unwrap()),
        );
        let conflict_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&ff_commit),
                &conflict_paths,
            ))
            .unwrap();
        let remote_conflict_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &conflict_tree,
                &[&ff_commit],
                "Remote conflict commit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_conflict_commit}:refs/heads/engram-data"),
            ],
        );
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            remote_conflict_commit
        );
        exchange.a.rename(&ids[1..2], "local conflicting edit");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .expect("expected isolated FolderGitConflict");
        assert!(conflict.conflict_worktree().is_dir());
        assert_ne!(conflict.conflict_worktree(), exchange.checkout.as_path());
        assert_eq!(git_text(&exchange.checkout, &["rev-parse", "HEAD"]), seed);
        assert_eq!(
            std::fs::read(git_dir.join("index")).unwrap(),
            index_snapshot
        );
        assert_eq!(
            std::fs::read_to_string(git_dir.join("MERGE_HEAD")).unwrap(),
            merge_head_snapshot
        );
    }

    #[test]
    fn sync_conflict_refuses_pending_manual_exports_before_publishing_a_choice() {
        for edited in [0, 1] {
            let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
            let ids = exchange.ids();
            let mut peer = exchange.tree.tasks[0].clone();
            peer.title = "Remote A".into();
            let path = format!("tasks/{}.json", peer.id.0);
            let branch = "refs/heads/engram-data";
            let incoming = commit_fixture_paths_at_ref(
                &remote,
                branch,
                &seed,
                &[&seed],
                "Edit A",
                &[(path.clone(), Some(crate::task_sync::pretty(&peer).unwrap()))].into(),
            );
            exchange.a.rename(&ids[..1], "local");
            let run = |opts: &FolderSyncOptions<'_>| {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, opts, |_| {}))
            };
            let error = run(&sync_options()).unwrap_err();
            let conflict = error.downcast_ref::<FolderGitConflict>().unwrap();
            let local = conflict.local_parent();
            exchange.git(&["merge", "--ff-only", local]);
            let file = conflict.conflict_worktree().join(".engram").join(path);
            let choice =
                crate::task_sync::pretty(&read_task_doc(exchange.code(), local, ids[0])).unwrap();
            std::fs::write(&file, &choice).unwrap();
            exchange.a.rename(&ids[edited..=edited], "manual");
            let title = exchange.a.title(ids[edited]);
            let profile = crate::work_service::task_sync_folder_counts::profile();
            exchange
                .a
                .service
                .export_task_sync_data_folder(&exchange.data(), &profile, false, None, Utc::now())
                .unwrap();
            let mut resolve = sync_options();
            resolve.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
            let refused = run(&resolve).unwrap_err();
            let reason = format!("{refused:#}");
            assert!(
                reason.contains("manual export") && reason.contains("--keep-files"),
                "{reason}"
            );
            let private = "refs/engram/data/engram-data";
            assert_eq!(git_text(exchange.code(), &["rev-parse", private]), local);
            assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
            assert_eq!(exchange.a.title(ids[edited]), title);
            assert_eq!(std::fs::read(&file).unwrap(), choice);
            if edited == 1 {
                // A previous build could already have pinned this plan
                // against the pending export before its SQLite rollback.
                let code = exchange.code();
                let common = code.join(".git");
                let project = &exchange.tree.project.project_id;
                let mut saved = load_conflict_state(code, &common, project, "engram-data")
                    .unwrap()
                    .unwrap();
                let (id, head) = exchange
                    .a
                    .service
                    .task_sync_folder_head(&profile, Utc::now())
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    head.disk,
                    crate::storage::FolderDisk::Written { .. }
                ));
                let plan = commit_fixture_paths(
                    code,
                    &common,
                    local,
                    &[local, &incoming],
                    "Interrupted choice",
                    &Default::default(),
                );
                let pin = super::super::task_sync_conflict::conflict_planned_pin_ref(
                    project,
                    "engram-data",
                    conflict.conflict_id(),
                );
                saved.phase = ConflictPhase::Publishing;
                saved.planned_merge_oid = Some(plan.clone());
                saved.publication_head = Some(id);
                super::super::task_sync_conflict::save_conflict_state_atomic(&common, &saved)
                    .unwrap();
                git_text(code, &["update-ref", &pin, &plan]);
                // The intent is durable but CAS has not run. A fresh
                // reader gets the same inputs and keeps the edited file.
                let retry = run(&sync_options()).unwrap_err();
                let replay = retry
                    .downcast_ref::<FolderGitConflict>()
                    .unwrap_or_else(|| panic!("{retry:#}"));
                let mut original = Vec::new();
                let mut recovered = Vec::new();
                conflict.write_json(&mut original).unwrap();
                replay.write_json(&mut recovered).unwrap();
                assert_eq!(recovered, original);
                assert_eq!(replay.conflict_id(), conflict.conflict_id());
                assert_eq!(std::fs::read(&file).unwrap(), choice);
                assert_eq!(git_text(code, &["rev-parse", private]), local);
                git_text(code, &["update-ref", private, &plan, local]);
            }
            let mut abort = sync_options();
            abort.conflict_action = SyncConflictAction::Abort {
                id: conflict.conflict_id(),
                mode: AbortConflictMode::KeepFiles,
            };
            assert_eq!(run(&abort).unwrap().local_head, local);
            assert_eq!(std::fs::read(&file).unwrap(), choice);
        }
    }

    #[test]
    fn sync_conflict_isolated_text_resolution_validation_and_resume() {
        check_isolated_text_resolution(false, AutomaticResolutionRow::Unchanged);
    }

    #[test]
    fn sync_resolves_a_conflict_by_preserving_local_acceptance() {
        check_isolated_text_resolution(true, AutomaticResolutionRow::Unchanged);
    }

    #[test]
    fn sync_resolves_after_reducing_an_oversized_automatic_task() {
        check_isolated_text_resolution(false, AutomaticResolutionRow::Oversized);
    }

    #[test]
    fn sync_resolves_after_replacing_a_malformed_automatic_task() {
        check_isolated_text_resolution(false, AutomaticResolutionRow::Malformed);
    }

    #[derive(Clone, Copy)]
    enum AutomaticResolutionRow {
        Unchanged,
        Oversized,
        Malformed,
    }

    fn check_isolated_text_resolution(
        peer_clears_acceptance: bool,
        automatic: AutomaticResolutionRow,
    ) {
        let (exchange, marker, _, seed) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();
        let common_dir = code.join(".git");

        // Remote updates task 0; local also updates task 0 -> genuine conflict.
        let task0_blob = git_text(
            &code,
            &["show", &format!("{seed}:.engram/tasks/{}.json", ids[0].0)],
        );
        let agreed: crate::task_sync::TaskDocument =
            crate::task_sync::parse(task0_blob.as_bytes()).unwrap();
        let mut peer_doc = agreed.clone();
        peer_doc.title = "Peer resolved candidate".into();
        if peer_clears_acceptance {
            assert!(!agreed.acceptance.is_empty() && agreed.acceptance_bindings.is_empty());
            peer_doc.acceptance.clear();
        }
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        if matches!(automatic, AutomaticResolutionRow::Malformed) {
            remote_paths.insert(
                format!("tasks/{}.json", ids[1].0),
                Some(b"{\"title\":".to_vec()),
            );
        } else if matches!(automatic, AutomaticResolutionRow::Oversized) {
            let mut peer_task1 = read_task_doc(&code, &seed, ids[1]);
            peer_task1.assigned_to = Some("p".repeat(600 * 1024));
            remote_paths.insert(
                format!("tasks/{}.json", ids[1].0),
                Some(crate::task_sync::pretty(&peer_task1).unwrap()),
            );
            exchange
                .a
                .service
                .work_update_on(
                    Some(&ids[1].0.to_string()),
                    crate::work_service::WorkUpdateInput::Revise {
                        patch: crate::WorkRevisionPatch {
                            outcome: Some("l".repeat(600 * 1024)),
                            ..Default::default()
                        },
                        idempotency_key: "large-local-outcome".into(),
                    },
                    crate::work_service::task_sync_folder_counts::fixture_now(),
                )
                .unwrap();
        }
        let remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &remote_paths,
            ))
            .unwrap();
        let remote_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tree,
                &[&seed],
                "Peer conflict edit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tip}:refs/heads/engram-data"),
            ],
        );
        exchange.a.rename(&ids[..1], "local conflict side");

        let mut open_push_opts = sync_options();
        open_push_opts.no_push = false;
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &open_push_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .expect("expected FolderGitConflict");
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();
        assert_eq!(conflict.incoming_parent(), remote_tip);
        assert!(conflict_wt.join(".engram/tasks").is_dir());

        // Ordinary sync refuses while the conflict is open.
        let blocked = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let expected = format!("--resolve-conflict {conflict_id} --no-push");
        assert!(format!("{blocked:#}").contains(&expected), "{blocked:#}");

        // An unresolved editor must fail without discarding its files.
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
        // The first ordinary retry requested prepare-only. Reusing
        // the original push-enabled continuation must still fail.
        resolve_opts.no_push = false;
        let refused = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(format!("{refused:#}").contains(&expected), "{refused:#}");
        resolve_opts.no_push = true;
        let unresolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        let expected = if matches!(automatic, AutomaticResolutionRow::Oversized) {
            "exceeds the per-file size limit"
        } else {
            "conflict markers"
        };
        assert!(
            format!("{unresolved:#}").contains(expected),
            "{unresolved:#}"
        );
        assert!(conflict_wt.is_dir());

        // Agent edits the task file directly in the isolated worktree (no manual git commit).
        let mut resolved_doc = agreed;
        resolved_doc.title = "Agent merged title".into();
        let task0_file = conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0));
        std::fs::write(
            &task0_file,
            crate::task_sync::pretty(&resolved_doc).unwrap(),
        )
        .unwrap();

        // Also resolve envelope conflict if present by keeping local's valid JSON.
        let local_env = git_text(
            &code,
            &["show", &format!("{local_parent}:.engram/project.json")],
        );
        std::fs::write(conflict_wt.join(".engram/project.json"), local_env).unwrap();
        let repaired = (!matches!(automatic, AutomaticResolutionRow::Unchanged)).then(|| {
            let path = conflict_wt.join(format!(".engram/tasks/{}.json", ids[1].0));
            let original = std::fs::read(&path).unwrap();
            if matches!(automatic, AutomaticResolutionRow::Oversized) {
                assert!(original.len() as u64 > directory::MAX_FILE_BYTES);
                let merged: crate::task_sync::TaskDocument =
                    crate::task_sync::parse(&original).unwrap();
                assert_eq!(merged.outcome.len(), 600 * 1024);
                assert_eq!(merged.assigned_to.as_ref().unwrap().len(), 600 * 1024);
            } else {
                assert!(
                    crate::task_sync::parse::<crate::task_sync::TaskDocument>(&original).is_err()
                );
            }
            let kept = read_task_doc(&code, &local_parent, ids[1]);
            std::fs::write(path, crate::task_sync::pretty(&kept).unwrap()).unwrap();
            kept
        });

        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert!(!receipt.pushed);
        assert_eq!(receipt.remote_head.as_deref(), Some(remote_tip.as_str()));
        assert!(
            receipt
                .conflict_notice
                .as_deref()
                .is_some_and(|n| n.contains("preserved")),
            "expected preservation notice, got: {:?}",
            receipt.conflict_notice
        );
        assert!(
            conflict_wt.is_dir() && !conflict_wt.join(".git").exists(),
            "resolved conflict directory must remain preserved as plain text without .git metadata"
        );
        let parents = git_text(&code, &["show", "-s", "--format=%P", &receipt.local_head]);
        assert_eq!(
            parents.split_whitespace().collect::<Vec<_>>(),
            vec![local_parent.as_str(), remote_tip.as_str()]
        );
        assert_eq!(exchange.a.title(ids[0]), "Agent merged title");
        assert_eq!(
            read_task_doc(&code, &receipt.local_head, ids[0]).acceptance,
            resolved_doc.acceptance,
        );
        if let Some(kept) = repaired {
            assert_eq!(read_task_doc(&code, &receipt.local_head, ids[1]), kept);
        }

        // Only a separate ordinary sync can now publish the reviewed result.
        let followup = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &open_push_opts, |_| {}),
            )
            .unwrap();
        assert!(followup.pushed);
        assert_eq!(followup.local_head, receipt.local_head);
    }

    #[test]
    fn sync_rechecks_unpushed_followup_after_two_interrupted_imports() {
        check_interrupted_followup(false);
    }

    #[test]
    fn sync_rechecks_attached_checkout_on_direct_followup_replay() {
        check_interrupted_followup(true);
    }

    fn check_interrupted_followup(edit_checkout: bool) {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let code = exchange.code();
        let ids = exchange.ids();
        let mut peer = exchange.tree.tasks[0].clone();
        peer.title = "Incoming choice".into();
        let chosen = crate::task_sync::pretty(&peer).unwrap();
        let edit = format!("tasks/{}.json", ids[0].0);
        let removed = format!("tasks/{}.json", ids[1].0);
        let branch = "refs/heads/engram-data";
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &seed,
            &[&seed],
            "Edit A",
            &[(edit.clone(), Some(chosen.clone()))].into(),
        );
        exchange.a.rename(&ids[..1], "Local choice");
        let run = |opts: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, opts, |_| {}))
        };
        let tip = || git_text(code, &["rev-parse", "refs/engram/data/engram-data"]);
        let mut push = sync_options();
        push.no_push = false;
        let err = run(&push).unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
        let file = conflict.conflict_worktree().join(".engram").join(edit);
        std::fs::write(&file, &chosen).unwrap();
        let mut resolve = sync_options();
        resolve.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        resolve.no_push = false;
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| bail!("resolution interrupted"))));
        });
        let crash = run(&resolve).unwrap_err();
        assert!(
            format!("{crash:#}").contains("resolution interrupted"),
            "{crash:#}"
        );
        let plan = tip();

        // Strengthen the hold on retry. The plan imports, but the merge
        // with the new deletion advances only Git before a second crash.
        let deletion = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &incoming,
            &[&incoming],
            "Remove B",
            &[(removed.clone(), None)].into(),
        );
        resolve.no_push = true;
        super::super::task_sync_conflict::AFTER_DIVERGENT_MERGE_CAS.with(|slot| {
            slot.set(Some(Box::new(|| bail!("follow-up interrupted"))));
        });
        let crash = run(&resolve).unwrap_err();
        assert!(
            format!("{crash:#}").contains("follow-up interrupted"),
            "{crash:#}"
        );
        let merge = tip();
        assert_eq!(
            git_text(code, &["show", "-s", "--format=%P", &merge]),
            format!("{plan} {deletion}")
        );
        assert_eq!(exchange.a.title(peer.id), peer.title);
        let task = &exchange.tree.tasks[1];
        assert_eq!(exchange.a.title(task.id), task.title);

        if edit_checkout {
            // Race the direct import while the fetched deletion is already
            // contained in the private merge. Then retry with the edit present.
            let mut edit = task.clone();
            edit.title = "Keep B on the attached branch".into();
            let target = commit_fixture_paths(
                code,
                &code.join(".git"),
                &seed,
                &[&seed],
                "Keep B",
                &[(removed, Some(crate::task_sync::pretty(&edit).unwrap()))].into(),
            );
            let db = exchange.a.database().to_owned();
            let checkout = exchange.checkout.clone();
            BEFORE_SYNC_REF_CAS.with(|slot| {
                slot.set(Some(Box::new(move || {
                    assert_sqlite_writer_lock_held(&db);
                    git_text(&checkout, &["merge", "--ff-only", &target]);
                })))
            });
            for retry in [&sync_options(), &resolve] {
                let refused = run(retry).unwrap_err();
                assert!(
                    format!("{refused:#}").contains("legacy data branch"),
                    "{refused:#}"
                );
                assert_eq!(tip(), merge);
                assert_eq!(exchange.a.title(task.id), task.title);
                assert_eq!(std::fs::read(&file).unwrap(), chosen);
                assert_eq!(read_task_doc(code, branch, task.id).title, edit.title);
                assert_eq!(git_text(&remote, &["rev-parse", branch]), deletion);
            }
            return;
        }

        // The restoration descends from the second parent only.
        let restored = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &deletion,
            &[&deletion],
            "Restore B before retry",
            &[(removed, Some(crate::task_sync::pretty(task).unwrap()))].into(),
        );
        let refused = run(&push).unwrap_err();
        assert!(
            format!("{refused:#}").contains("bound to")
                && format!("{refused:#}").contains("--no-push"),
            "{refused:#}"
        );
        assert_eq!(tip(), merge);
        assert_eq!(std::fs::read(&file).unwrap(), chosen);
        let receipt = run(&sync_options()).unwrap();
        assert!(!receipt.pushed);
        assert_eq!(
            git_text(code, &["show", "-s", "--format=%P", &receipt.local_head]),
            format!("{merge} {restored}")
        );
        assert_eq!(exchange.a.title(task.id), task.title);
        assert_eq!(exchange.a.title(peer.id), peer.title);
        assert_eq!(git_text(&remote, &["rev-parse", branch]), restored);
        assert!(
            load_conflict_state(
                code,
                &code.join(".git"),
                &exchange.tree.project.project_id,
                "engram-data"
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(run(&sync_options()).unwrap().local_head, receipt.local_head);
    }

    #[test]
    fn sync_conflict_rechecks_restoration_after_ref_update_before_import() {
        check_interrupted_restoration(InterruptedChange::Restoration);
    }

    #[test]
    fn sync_conflict_recovers_a_pre_upgrade_plan_after_remote_restoration() {
        check_interrupted_restoration(InterruptedChange::PreUpgrade);
    }

    #[test]
    fn sync_pinned_resolution_fences_the_attached_checkout_on_replay() {
        check_interrupted_restoration(InterruptedChange::Checkout);
    }

    #[test]
    fn sync_cancels_unapplied_plan_across_a_later_manual_export() {
        for confirmed in [false, true] {
            check_interrupted_restoration(InterruptedChange::ManualExport { confirmed });
        }
    }

    enum InterruptedChange {
        ManualExport { confirmed: bool },
        Restoration,
        PreUpgrade,
        Checkout,
    }

    fn check_interrupted_restoration(case: InterruptedChange) {
        let pre_upgrade = matches!(case, InterruptedChange::PreUpgrade);
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let code = exchange.code();
        let ids = exchange.ids();
        let mut peer = exchange.tree.tasks[0].clone();
        peer.title = "Incoming choice".into();
        let chosen = crate::task_sync::pretty(&peer).unwrap();
        let edit = format!("tasks/{}.json", ids[0].0);
        let removed = format!("tasks/{}.json", ids[1].0);
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Edit A and remove B",
            &[
                (edit.clone(), Some(chosen.clone())),
                (removed.clone(), None),
            ]
            .into(),
        );
        exchange.a.rename(&ids[..1], "Local choice");
        let run = |opts: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, opts, |_| {}))
        };
        let err = run(&sync_options()).unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
        let dir = conflict.conflict_worktree().join(".engram");
        let file = dir.join(&edit);
        std::fs::write(&file, &chosen).unwrap();
        assert!(!dir.join(&removed).exists());
        if matches!(case, InterruptedChange::ManualExport { .. }) {
            exchange.git(&["merge", "--ff-only", conflict.local_parent()]);
        }
        let mut resolve = sync_options();
        resolve.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let tip = || git_text(code, &["rev-parse", "refs/engram/data/engram-data"]);
        // Choosing incoming leaves no task delta against that parent.
        // Neither editing nor replay may retire B before validating C.
        let check_invalid_advance = |base: &str, retry: &FolderSyncOptions<'_>| {
            if !matches!(case, InterruptedChange::Restoration) {
                return base.to_owned();
            }
            let mut other = exchange.tree.tasks[1].clone();
            other.id = WorkId(uuid::Uuid::now_v7());
            let path = format!("tasks/{}.json", other.id.0);
            let mut invalid = serde_json::to_value(&other).unwrap();
            let value = "invalid-unrelated-peer-lifecycle";
            invalid["lifecycle"] = value.into();
            let advance = |parent: &str, bytes| {
                commit_fixture_paths_at_ref(
                    &remote,
                    "refs/heads/engram-data",
                    parent,
                    &[parent],
                    "Change independent C",
                    &[(path.clone(), bytes)].into(),
                )
            };
            let broken = advance(base, Some(serde_json::to_vec_pretty(&invalid).unwrap()));
            let before = tip();
            let title = exchange.a.title(ids[0]);
            let refusal = run(retry).unwrap_err();
            let detail = format!("{refusal:#}");
            assert!(
                detail.contains(value) && detail.contains("stale conflict resolution"),
                "{detail}"
            );
            assert_eq!(tip(), before);
            assert_eq!(exchange.a.title(ids[0]), title);
            assert_eq!(exchange.a.title(ids[1]), "task 1");
            assert_eq!(std::fs::read(&file).unwrap(), chosen);
            advance(&broken, None)
        };
        let incoming = check_invalid_advance(&incoming, &resolve);
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| bail!("interrupted before SQLite commit"))));
        });
        let crash = run(&resolve).unwrap_err();
        assert!(
            format!("{crash:#}").contains("interrupted before SQLite commit"),
            "{crash:#}"
        );
        let planned = tip();
        let incoming = check_invalid_advance(&incoming, &sync_options());
        assert_ne!(planned, conflict.local_parent());
        let common = code.join(".git");
        let mut state = load_conflict_state(
            code,
            &common,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .unwrap();
        let save = |record: &SyncConflictState| {
            super::super::task_sync_conflict::save_conflict_state_atomic(&common, record).unwrap()
        };
        assert!(state.publication_head.is_some() && state.initial_task_changes.is_some());
        if let InterruptedChange::ManualExport { confirmed } = case {
            let profile = crate::work_service::task_sync_folder_counts::profile();
            let export = || {
                exchange
                    .a
                    .service
                    .export_task_sync_data_folder(
                        &exchange.data(),
                        &profile,
                        false,
                        None,
                        Utc::now(),
                    )
                    .unwrap();
            };
            exchange.a.rename(&ids[1..], "manual");
            let title = exchange.a.title(ids[1]);
            export();
            if confirmed {
                exchange.commit("Manual export while resolution awaits recovery");
                export();
            }
            let head = || {
                exchange
                    .a
                    .service
                    .task_sync_folder_head(&profile, Utc::now())
                    .unwrap()
                    .unwrap()
            };
            let (manual, record) = head();
            assert_ne!(Some(&manual), state.publication_head.as_ref());
            assert_eq!(record.import_basis().is_some(), confirmed);
            let checkout = || git_text(&exchange.checkout, &["rev-parse", "HEAD"]);
            let before = checkout();
            let exported = exchange.checkout.join(".engram").join(&removed);
            let bytes = std::fs::read(&exported).unwrap();
            let err = run(&resolve).unwrap_err();
            assert!(format!("{err:#}").contains("--keep-files"), "{err:#}");
            assert_eq!(tip(), planned);
            let mut abort = sync_options();
            abort.conflict_action = SyncConflictAction::Abort {
                id: conflict.conflict_id(),
                mode: AbortConflictMode::KeepFiles,
            };
            assert_eq!(run(&abort).unwrap().local_head, conflict.local_parent());
            assert_eq!(head().0, manual);
            assert_eq!(exchange.a.title(ids[1]), title);
            assert_eq!(checkout(), before);
            assert_eq!(std::fs::read(&exported).unwrap(), bytes);
            assert_eq!(std::fs::read(&file).unwrap(), chosen);
            assert_eq!(
                git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
                incoming
            );
            if !confirmed {
                exchange.commit("Finish preserved manual export");
            }
            let fresh = run(&sync_options()).unwrap_err();
            let next = fresh
                .downcast_ref::<FolderGitConflict>()
                .unwrap_or_else(|| panic!("{fresh:#}"));
            assert_eq!(next.local_parent(), checkout());
            assert_eq!(next.incoming_parent(), incoming);
            return;
        }
        if matches!(case, InterruptedChange::Checkout) {
            let mut task = exchange.tree.tasks[1].clone();
            task.title = "Unpublished B edit".into();
            let parent = conflict.local_parent();
            let advance = commit_fixture_paths(
                code,
                &common,
                parent,
                &[parent],
                "Edit B on the attached branch",
                &[(removed, Some(crate::task_sync::pretty(&task).unwrap()))].into(),
            );
            let checkout = exchange.checkout.clone();
            let db = exchange.a.database().to_path_buf();
            let target = advance.clone();
            BEFORE_SYNC_REF_CAS.with(|slot| {
                slot.set(Some(Box::new(move || {
                    assert_sqlite_writer_lock_held(&db);
                    git_text(&checkout, &["merge", "--ff-only", &target]);
                })))
            });
            // First race the final verification. Ordinary and explicit
            // retries must then notice the branch before entering import.
            for retry in [&resolve, &sync_options(), &resolve] {
                let refused = run(retry).unwrap_err();
                let message = format!("{refused:#}");
                assert!(
                    message.contains("legacy data branch") && message.contains("--keep-files"),
                    "{message}"
                );
                assert_eq!(tip(), planned);
                assert_eq!(exchange.a.title(task.id), "task 1");
                assert_eq!(std::fs::read(&file).unwrap(), chosen);
                assert_eq!(
                    git_text(&exchange.checkout, &["rev-parse", "HEAD"]),
                    advance
                );
            }
            let mut abort = sync_options();
            abort.conflict_action = SyncConflictAction::Abort {
                id: conflict.conflict_id(),
                mode: AbortConflictMode::KeepFiles,
            };
            assert_eq!(run(&abort).unwrap().local_head, parent);
            assert_eq!(std::fs::read(&file).unwrap(), chosen);
            let fresh = run(&sync_options()).unwrap_err();
            let next = fresh
                .downcast_ref::<FolderGitConflict>()
                .unwrap_or_else(|| panic!("{fresh:#}"));
            assert_eq!(next.local_parent(), advance);
            assert_eq!(exchange.a.title(task.id), task.title);
            return;
        }
        if pre_upgrade {
            // The previous writer persisted the pin and parents but
            // omitted the import receipt, publication head and initial changes.
            state.publication_head = None;
            state.planned_import = None;
            state.initial_task_changes = None;
            save(&state);
        } else {
            exchange.a.rename(&ids[..1], "changed after ref update");
            let refused = run(&resolve).unwrap_err();
            let message = format!("{refused:#}");
            assert!(
                message.contains("stale conflict resolution")
                    && message.contains(&format!(
                        "--abort-conflict {} --keep-files",
                        conflict.conflict_id()
                    )),
                "{message}"
            );
            assert_eq!(tip(), planned);
            assert_eq!(std::fs::read(&file).unwrap(), chosen);
        }
        let local_title = exchange.a.title(ids[0]);
        let restored = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &incoming,
            &[&incoming],
            "Restore B",
            &[(
                removed.clone(),
                Some(crate::task_sync::pretty(&exchange.tree.tasks[1]).unwrap()),
            )]
            .into(),
        );
        std::fs::write(&file, b"later edits").unwrap();
        for retry in [&resolve, &sync_options()] {
            let error = run(retry).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("before its local retirement")
                    && message.contains(&removed)
                    && message.contains("--keep-files"),
                "{message}"
            );
            assert_eq!(exchange.a.title(ids[0]), local_title);
            assert_eq!(exchange.a.title(ids[1]), "task 1");
            assert_eq!(tip(), planned);
            assert_eq!(std::fs::read(&file).unwrap(), b"later edits");
        }

        // Explicit cancellation releases only this unapplied private ref.
        let mut abort = sync_options();
        abort.conflict_action = SyncConflictAction::Abort {
            id: conflict.conflict_id(),
            mode: AbortConflictMode::KeepFiles,
        };
        if !pre_upgrade {
            // A matching commit alone cannot replace the recorded head ID.
            let mut mismatched = state.clone();
            mismatched.publication_head = Some(crate::ObjectId::mint());
            save(&mismatched);
            let err = run(&abort).unwrap_err();
            assert!(
                format!("{err:#}").contains("SQLite basis changed"),
                "{err:#}"
            );
            assert_eq!(tip(), planned);
            save(&state);
        }
        assert_eq!(run(&abort).unwrap().local_head, conflict.local_parent());
        assert_eq!(std::fs::read(&file).unwrap(), b"later edits");
        let fresh = run(&sync_options()).unwrap_err();
        let next = fresh.downcast_ref::<FolderGitConflict>().unwrap();
        assert_eq!(next.incoming_parent(), restored);
        let next_dir = next.conflict_worktree().join(".engram");
        assert!(next_dir.join(removed).exists());
        std::fs::write(next_dir.join(edit), chosen).unwrap();
        resolve.conflict_action = SyncConflictAction::Resolve(next.conflict_id());
        run(&resolve).unwrap();
        assert_eq!(exchange.a.title(ids[1]), "task 1");
        assert_eq!(exchange.a.title(ids[0]), peer.title);
    }

    #[test]
    fn sync_conflict_resumes_from_write_ahead_intent_after_post_cas_crash_preserving_later_edits() {
        for add_later_edit in [false, true] {
            let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
            let code = exchange.code().to_path_buf();
            let ids = exchange.ids();

            let mut peer_doc = exchange.tree.tasks[0].clone();
            peer_doc.title = "Peer crash test".into();
            let mut remote_paths = std::collections::BTreeMap::new();
            remote_paths.insert(
                format!("tasks/{}.json", ids[0].0),
                Some(crate::task_sync::pretty(&peer_doc).unwrap()),
            );
            let _remote_tip = commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/engram-data",
                &seed,
                &[&seed],
                "Peer crash edit",
                &remote_paths,
            );
            exchange.a.rename(&ids[..1], "local crash side");

            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap_err();
            let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
            let conflict_id = conflict.conflict_id().to_owned();
            let conflict_wt = conflict.conflict_worktree().to_path_buf();
            let local_parent = conflict.local_parent().to_owned();

            let mut resolved_doc = peer_doc;
            resolved_doc.title = "Published before crash".into();
            let task0_file = conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0));
            std::fs::write(
                &task0_file,
                crate::task_sync::pretty(&resolved_doc).unwrap(),
            )
            .unwrap();
            let local_env = git_text(
                &code,
                &["show", &format!("{local_parent}:.engram/project.json")],
            );
            std::fs::write(conflict_wt.join(".engram/project.json"), local_env).unwrap();

            // Inject a crash right AFTER CAS update-ref succeeded (while phase is still Publishing).
            let hook_file = task0_file.clone();
            AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
                slot.set(Some(Box::new(move || {
                    if add_later_edit {
                        std::fs::write(&hook_file, b"{\"later\":\"agent note\"}\n").unwrap();
                    }
                    bail!("simulated crash right after conflict CAS")
                })));
            });
            let mut resolve_opts = sync_options();
            resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
            resolve_opts.include_memories = add_later_edit;
            let crash = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &resolve_opts, |_| {}),
                )
                .unwrap_err();
            assert!(format!("{crash:#}").contains("simulated crash"));
            let published_oid = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
            assert_ne!(published_oid, local_parent);

            if add_later_edit {
                let refused = sync_runtime()
                    .block_on(
                        exchange
                            .a
                            .service
                            .sync_task_folder(&marker, &sync_options(), |_| {}),
                    )
                    .unwrap_err();
                assert!(format!("{refused:#}").contains("--include-memories"));
                assert_eq!(
                    git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
                    published_oid
                );
                resolve_opts.conflict_action = SyncConflictAction::None;
            }
            // Retrying `--resolve-conflict` recognizes `planned_merge_oid` from Git
            // ancestry without guessing from disk, imports `published_oid`, and
            // preserves the editable conflict directory on disk in all cases.
            let resumed = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &resolve_opts, |_| {}),
                )
                .unwrap();
            if add_later_edit {
                assert!(
                    directory::committed_folder_basis_in(&code, &resumed.local_head)
                        .unwrap()
                        .unwrap()
                        .memory_capable
                );
                assert!(
                    sync_runtime()
                        .block_on(is_ancestor_in(&code, &published_oid, &resumed.local_head))
                        .unwrap()
                );
            } else {
                assert_eq!(resumed.local_head, published_oid);
            }
            assert_eq!(exchange.a.title(ids[0]), "Published before crash");
            if add_later_edit {
                assert!(
                    conflict_wt.is_dir(),
                    "later agent edit must be preserved on disk"
                );
                assert_eq!(
                    std::fs::read(&task0_file).unwrap(),
                    b"{\"later\":\"agent note\"}\n"
                );
                assert!(resumed.conflict_notice.is_some());
            } else {
                assert!(
                    conflict_wt.is_dir() && !conflict_wt.join(".git").exists(),
                    "published conflict directory must remain preserved as plain text on resume"
                );
                assert!(resumed.conflict_notice.is_some());
            }
        }
    }

    #[test]
    fn sync_conflict_abort_protects_agent_edits_unless_explicitly_chosen() {
        let open_edited_conflict = || {
            let (exchange, marker, _, seed) = setup_migrated_sync_exchange();
            let code = exchange.code().to_path_buf();
            let ids = exchange.ids();
            let common_dir = code.join(".git");

            let mut peer_doc = exchange.tree.tasks[0].clone();
            peer_doc.title = "Peer abort test".into();
            let mut remote_paths = std::collections::BTreeMap::new();
            remote_paths.insert(
                format!("tasks/{}.json", ids[0].0),
                Some(crate::task_sync::pretty(&peer_doc).unwrap()),
            );
            let remote_tip = commit_fixture_paths(
                &code,
                &common_dir,
                &seed,
                &[&seed],
                "Peer abort edit",
                &remote_paths,
            );
            git_push(
                &code,
                &[
                    "push",
                    "origin",
                    &format!("{remote_tip}:refs/heads/engram-data"),
                ],
            );
            exchange.a.rename(&ids[..1], "local abort side");

            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap_err();
            let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
            let conflict_id = conflict.conflict_id().to_owned();
            let conflict_wt = conflict.conflict_worktree().to_path_buf();
            let task0_file = conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0));
            std::fs::write(&task0_file, b"{\"agent\":\"in-progress edit\"}\n").unwrap();
            (exchange, marker, conflict_id, conflict_wt, task0_file)
        };

        // RefuseIfEdited leaves the edited conflict intact, and KeepFiles then
        // aborts that same conflict while preserving the agent's file on disk.
        {
            let (exchange, marker, conflict_id, conflict_wt, task0_file) = open_edited_conflict();
            let mut refuse_opts = sync_options();
            refuse_opts.conflict_action = SyncConflictAction::Abort {
                id: &conflict_id,
                mode: AbortConflictMode::RefuseIfEdited,
            };
            let error = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &refuse_opts, |_| {}),
                )
                .unwrap_err();
            assert!(format!("{error:#}").contains("--keep-files"));
            assert!(conflict_wt.is_dir());
            assert_eq!(
                std::fs::read(&task0_file).unwrap(),
                b"{\"agent\":\"in-progress edit\"}\n"
            );

            let mut keep_opts = sync_options();
            keep_opts.conflict_action = SyncConflictAction::Abort {
                id: &conflict_id,
                mode: AbortConflictMode::KeepFiles,
            };
            let receipt = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &keep_opts, |_| {}),
                )
                .unwrap();
            assert!(receipt.conflict_notice.is_some());
            assert!(conflict_wt.is_dir());
            assert_eq!(
                std::fs::read(&task0_file).unwrap(),
                b"{\"agent\":\"in-progress edit\"}\n"
            );
        }

        // DiscardEdits explicitly removes the edited conflict directory.
        {
            let (exchange, marker, conflict_id, conflict_wt, _) = open_edited_conflict();
            let mut discard_opts = sync_options();
            discard_opts.conflict_action = SyncConflictAction::Abort {
                id: &conflict_id,
                mode: AbortConflictMode::DiscardEdits,
            };
            let receipt = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &discard_opts, |_| {}),
                )
                .unwrap();
            assert!(receipt.conflict_notice.is_none());
            assert!(!conflict_wt.exists());
        }
    }

    #[test]
    fn sync_ref_cas_refuses_competing_ref_advance() {
        let (exchange, marker, _, seed) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // Inject a competing advance on `refs/engram/data/engram-data` right before export CAS.
        exchange.a.rename(&ids[..1], "competing cas test");
        let code_for_hook = code.clone();
        let seed_for_hook = seed.clone();
        let competing = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let competing_hook = std::rc::Rc::clone(&competing);
        BEFORE_SYNC_REF_CAS.with(|slot| {
            slot.set(Some(Box::new(move || {
                let tree = git_text(
                    &code_for_hook,
                    &["rev-parse", &format!("{seed_for_hook}^{{tree}}")],
                );
                let oid = git_text(
                    &code_for_hook,
                    &[
                        "commit-tree",
                        "--no-gpg-sign",
                        &tree,
                        "-p",
                        &seed_for_hook,
                        "-m",
                        "Competing ref advance",
                    ],
                );
                run(
                    &code_for_hook,
                    &[
                        "update-ref",
                        "--no-deref",
                        "refs/engram/data/engram-data",
                        &oid,
                        &seed_for_hook,
                    ],
                );
                *competing_hook.borrow_mut() = oid;
            })));
        });
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("advance the sync branch reference"));
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            *competing.borrow()
        );
    }

    #[test]
    fn sync_conflict_resolve_cas_refusal_preserves_agent_edits() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Create a peer commit changing task0 and push to origin.
        let mut remote_doc = read_task_doc(&code, &seed, ids[0]);
        remote_doc.title = "Peer title for CAS conflict test".into();
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&remote_doc).unwrap()),
        );
        let remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &remote_paths,
            ))
            .unwrap();
        let remote_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tree,
                &[&seed],
                "Peer conflict commit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tip}:refs/heads/engram-data"),
            ],
        );

        // Local divergent edit on task0 opens an isolated conflict worktree.
        exchange
            .a
            .rename(&ids[..1], "Local title for CAS conflict test");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();

        // Agent edits the conflicted task file to a clean valid JSON document.
        let mut resolved = read_task_doc(&code, &local_parent, ids[0]);
        resolved.title = "Agent resolved title before competing CAS".into();
        let resolved_bytes = crate::task_sync::pretty(&resolved).unwrap();
        let task0_file = conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0));
        std::fs::write(&task0_file, &resolved_bytes).unwrap();

        // Inject a competing advance on `refs/engram/data/engram-data` right before
        // `--resolve-conflict` runs CAS `update-ref`.
        let code_for_hook = code.clone();
        let local_for_hook = local_parent.clone();
        let competing = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let competing_hook = std::rc::Rc::clone(&competing);
        BEFORE_SYNC_REF_CAS.with(|slot| {
            slot.set(Some(Box::new(move || {
                let tree = git_text(
                    &code_for_hook,
                    &["rev-parse", &format!("{local_for_hook}^{{tree}}")],
                );
                let oid = git_text(
                    &code_for_hook,
                    &[
                        "commit-tree",
                        "--no-gpg-sign",
                        &tree,
                        "-p",
                        &local_for_hook,
                        "-m",
                        "Competing advance during conflict resolution",
                    ],
                );
                run(
                    &code_for_hook,
                    &[
                        "update-ref",
                        "--no-deref",
                        "refs/engram/data/engram-data",
                        &oid,
                        &local_for_hook,
                    ],
                );
                *competing_hook.borrow_mut() = oid;
            })));
        });

        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
        let cas_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        let message = format!("{cas_err:#}");
        let competing_oid = competing.borrow().clone();
        assert!(
            message.contains(&local_parent) && message.contains(&competing_oid),
            "expected CAS refusal naming both OIDs, got: {message}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            competing_oid
        );
        assert!(conflict_wt.is_dir());
        assert_eq!(std::fs::read(&task0_file).unwrap(), resolved_bytes);
    }

    #[test]
    fn sync_conflict_resolve_refuses_dropped_memory_profile() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Peer enables memory_profile and edits task0 on origin.
        let seed_env = git_text(&code, &["show", &format!("{seed}:.engram/project.json")]);
        let mut peer_env: serde_json::Value = serde_json::from_str(&seed_env).unwrap();
        peer_env["memory_profile"] = serde_json::json!(crate::task_sync::memories::FORMAT);
        let mut peer_doc = read_task_doc(&code, &seed, ids[0]);
        peer_doc.title = "Peer title with memories enabled".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            "project.json".into(),
            Some(serde_json::to_vec_pretty(&peer_env).unwrap()),
        );
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&seed],
                "Peer enables memory profile with conflicting task edit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Local edits task0 without memory profile -> isolated conflict.
        exchange.a.rename(&ids[..1], "Local title without memories");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();

        // Agent resolves task0 cleanly but overwrites project.json with the
        // pre-memory local envelope (dropping `memory_profile`).
        let mut resolved = read_task_doc(&code, &local_parent, ids[0]);
        resolved.title = "Resolved title dropping memory profile".into();
        std::fs::write(
            conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved).unwrap(),
        )
        .unwrap();
        let local_env = git_text(
            &code,
            &["show", &format!("{local_parent}:.engram/project.json")],
        );
        std::fs::write(conflict_wt.join(".engram/project.json"), local_env).unwrap();

        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
        let refusal = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{refusal:#}").contains("drops its memory profile"),
            "expected memory-profile drop refusal, got: {refusal:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_parent
        );
        assert!(conflict_wt.is_dir());
    }

    #[test]
    fn sync_ref_migration_preserves_unpublished_work_and_guards_legacy_coexistence() {
        // (a) Unpublished local commit on legacy `refs/heads/engram-data` is preserved and pushed.
        let (exchange, marker, remote, seed) = setup_sync_exchange_with_head(2);
        let ids = exchange.ids();
        exchange.a.rename(&ids[..1], "unpublished legacy commit");
        exchange
            .a
            .service
            .export_task_sync_data_folder(
                &exchange.data(),
                &crate::work_service::task_sync_folder_counts::profile(),
                false,
                None,
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap();
        exchange.commit("Unpublished local work");
        let unpublished_tip = exchange.data().head_commit().unwrap().to_owned();
        exchange
            .a
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                None,
                false,
                false,
                None,
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap();
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            seed
        );

        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let migrated = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(migrated.local_head, unpublished_tip);
        assert!(migrated.pushed);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            unpublished_tip
        );

        // (b) New sync advances `refs/engram/data/engram-data` to C2; legacy folder export
        // at old C1 refuses safely via export_basis_mismatch.
        exchange.a.rename(&ids[1..2], "post-migration C2");
        let c2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_ne!(c2.local_head, unpublished_tip);
        let legacy_err = exchange
            .a
            .service
            .export_task_sync_data_folder(
                &exchange.data(),
                &crate::work_service::task_sync_folder_counts::profile(),
                false,
                None,
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap_err();
        assert!(
            format!("{legacy_err:#}").contains("does not match the admitted export basis"),
            "expected safe legacy client refusal, got: {legacy_err:#}"
        );

        // (c) An independent commit made on `refs/heads/engram-data` after migration
        // causes the new sync to refuse rather than silently ignoring it.
        std::fs::write(
            exchange.checkout.join(".engram/.gitignore"),
            "# legacy commit\n",
        )
        .unwrap();
        exchange.commit("Diverged legacy branch commit");
        let diverged_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{diverged_err:#}").contains("diverged")
                || format!("{diverged_err:#}").contains("not contained in"),
            "expected diverged legacy branch refusal, got: {diverged_err:#}"
        );

        // (d) Started uncommitted export in `.engram-data` refuses migration cleanly.
        let (exchange2, marker2, _) = setup_sync_exchange();
        let ids2 = exchange2.ids();
        exchange2.a.rename(&ids2[..1], "started legacy export");
        exchange2
            .a
            .service
            .export_task_sync_data_folder(
                &exchange2.data(),
                &crate::work_service::task_sync_folder_counts::profile(),
                false,
                None,
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap();
        let blocked_migration = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{blocked_migration:#}").contains("uncommitted")
                || format!("{blocked_migration:#}").contains("started"),
            "expected migration refusal on started export, got: {blocked_migration:#}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(
                    exchange2.code(),
                    "refs/engram/data/engram-data"
                ))
                .unwrap()
                .is_none(),
            "failed migration must not create sync ref"
        );
    }

    #[test]
    fn sync_divergent_merge_preserves_criss_cross_revert_via_virtual_base() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();
        let common_dir = code.join(".git");

        let task0_blob = git_text(
            &code,
            &["show", &format!("{seed}:.engram/tasks/{}.json", ids[0].0)],
        );
        let task1_blob = git_text(
            &code,
            &["show", &format!("{seed}:.engram/tasks/{}.json", ids[1].0)],
        );
        let orig_doc0: crate::task_sync::TaskDocument =
            crate::task_sync::parse(task0_blob.as_bytes()).unwrap();
        let orig_doc1: crate::task_sync::TaskDocument =
            crate::task_sync::parse(task1_blob.as_bytes()).unwrap();

        let mut mod_doc0 = orig_doc0.clone();
        mod_doc0.title = "Changed title on side A".into();
        let mut p1 = std::collections::BTreeMap::new();
        p1.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&mod_doc0).unwrap()),
        );
        let t1 = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &p1,
            ))
            .unwrap();
        let a1 = sync_runtime()
            .block_on(commit_tree_in(&code, &t1, &[&seed], "A1"))
            .unwrap();

        let mut mod_doc1 = orig_doc1.clone();
        mod_doc1.title = "Changed title on side B".into();
        let mut p2 = std::collections::BTreeMap::new();
        p2.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&mod_doc1).unwrap()),
        );
        let t2 = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &p2,
            ))
            .unwrap();
        let b1 = sync_runtime()
            .block_on(commit_tree_in(&code, &t2, &[&seed], "B1"))
            .unwrap();

        // A2 merges A1 + B1 (contains both mod_doc0 and mod_doc1).
        let mut p_both = p1.clone();
        p_both.extend(p2.clone());
        let t_both = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &p_both,
            ))
            .unwrap();
        let a2 = sync_runtime()
            .block_on(commit_tree_in(&code, &t_both, &[&a1, &b1], "A2"))
            .unwrap();

        // B2 merges B1 + A1 and reverts task0 back to orig_doc0.
        let b2 = sync_runtime()
            .block_on(commit_tree_in(&code, &t2, &[&b1, &a1], "B2 revert"))
            .unwrap();

        // Place A2 on local sync ref and import into SQLite; push B2 to origin.
        sync_runtime()
            .block_on(cas_update_ref(
                &code,
                "refs/engram/data/engram-data",
                &a2,
                None,
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "--force",
                "origin",
                &format!("{b2}:refs/heads/engram-data"),
            ],
        );

        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_ne!(receipt.local_head, a2);
        let merged0 = git_text(
            &code,
            &[
                "show",
                &format!("{}:.engram/tasks/{}.json", receipt.local_head, ids[0].0),
            ],
        );
        let merged_doc: crate::task_sync::TaskDocument =
            crate::task_sync::parse(merged0.as_bytes()).unwrap();
        assert_eq!(merged_doc.title, orig_doc0.title);
    }

    #[test]
    fn only_envelope_content_conflict_and_git_version_parsers_are_strict() {
        let envelope = [b".engram/project.json".as_slice()];
        let valid: [&[u8]; 9] = [
            b"1",
            b".engram/tasks/a.json",
            b"Auto-merging",
            b"Auto-merging .engram/tasks/a.json",
            b"1",
            b".engram/project.json",
            b"CONFLICT (contents)",
            b"CONFLICT (content): Merge conflict in .engram/project.json",
            b"",
        ];
        assert!(only_envelope_content_conflict(
            &envelope,
            &mut valid.into_iter()
        ));

        let hidden_dir_rename: [&[u8]; 9] = [
            b"1",
            b".engram/project.json",
            b"CONFLICT (contents)",
            b"Merge conflict",
            b"2",
            b".engram/tasks/a.json",
            b".engram/tasks/b.json",
            b"CONFLICT (directory rename split)",
            b"Directory rename split",
        ];
        assert!(!only_envelope_content_conflict(
            &envelope,
            &mut hidden_dir_rename.into_iter()
        ));

        let binary_conflict: [&[u8]; 4] = [
            b"1",
            b".engram/project.json",
            b"CONFLICT (binary)",
            b"Binary conflict",
        ];
        assert!(!only_envelope_content_conflict(
            &envelope,
            &mut binary_conflict.into_iter()
        ));

        let malformed: [&[u8]; 2] = [b"not-a-number", b".engram/project.json"];
        assert!(!only_envelope_content_conflict(
            &envelope,
            &mut malformed.into_iter()
        ));
        assert!(!only_envelope_content_conflict(
            &envelope,
            &mut std::iter::empty()
        ));

        assert!(parse_sync_git_version(b"git version 2.43.0\n").is_ok());
        assert!(parse_sync_git_version(b"git version 2.51.2.windows.1\n").is_ok());
        assert!(
            parse_sync_git_version(b"git version 2.42.9\n")
                .unwrap_err()
                .is::<OldSyncGit>()
        );
        assert!(parse_sync_git_version(b"git version 2.40.0\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.39.9\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.38.0\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.31.0\n").is_err());
        assert!(
            !parse_sync_git_version(b"unexpected")
                .unwrap_err()
                .is::<OldSyncGit>()
        );

        let spec = "deadbeef:refs/heads/engram-data";
        assert!(is_retryable_push_rejection(
            "!\tdeadbeef:refs/heads/engram-data\t[rejected] (fetch first)\n",
            spec
        ));
        assert!(is_retryable_push_rejection(
            "!\tdeadbeef:refs/heads/engram-data\t[rejected] (non-fast-forward)\n",
            spec
        ));
        assert!(is_retryable_push_rejection(
            "!\tdeadbeef:refs/heads/engram-data\t[remote rejected] (failed to update ref)\n",
            spec
        ));
        assert!(!is_retryable_push_rejection(
            "!\tdeadbeef:refs/heads/engram-data\t[remote rejected] (hook declined)\n",
            spec
        ));
    }

    #[test]
    fn sync_ref_export_recovers_after_post_cas_crash_and_keeps_post_crash_edit_owed() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // First local edit: inject a simulated crash right after CAS `update-ref`
        // and before SQLite confirmation.
        exchange.a.rename(&ids[..1], "first edit before crash");
        let service = &exchange.a.service;
        let task = ids[1].0.to_string();
        let now = Utc::now();
        let complete = |name: &str, at| {
            let verbs = crate::AgentVerbs::new(
                exchange.a.database().to_owned(),
                service.project_id.clone(),
                name.into(),
                crate::SessionId(name.into()),
                None,
            );
            verbs
                .claim(
                    crate::ClaimInput {
                        work_ref: task.clone(),
                        ttl_seconds: None,
                        recover: None,
                    },
                    at,
                )
                .unwrap();
            verbs
                .done(
                    crate::DoneInput {
                        work_ref: Some(task.clone()),
                        summary: Some(name.into()),
                        ..Default::default()
                    },
                    at,
                )
                .unwrap();
        };
        complete("first", now);
        AFTER_EXPORT_CAS_BEFORE_CONFIRM.with(|slot| {
            slot.set(Some(Box::new(|| {
                anyhow::bail!("simulated crash after export CAS before SQLite confirmation")
            })));
        });
        let crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated crash after export CAS"));
        let crashed_tip = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // Before retrying sync, the agent makes ANOTHER local edit to the SAME task.
        exchange.a.rename(&ids[..1], "second edit after crash");
        let first = read_task_doc(&code, &crashed_tip, ids[1])
            .completion
            .unwrap();
        assert_eq!(first.summary, "first");
        service
            .work_update_on(
                Some(&task),
                crate::WorkUpdateInput::Reopen {
                    reason: "new execution".into(),
                    idempotency_key: "reopen".into(),
                },
                now + chrono::Duration::seconds(1),
            )
            .unwrap();
        let second = now + chrono::Duration::seconds(2);
        complete("second", second);

        // Retry sync: write-ahead export intent must recover confirmation for
        // `crashed_tip` (no false peer overlap!), then export and push the
        // post-crash edit cleanly.
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let recovered = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(recovered.pushed);
        assert_ne!(recovered.local_head, crashed_tip);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            recovered.local_head
        );
        let final_doc = read_task_doc(&code, &recovered.local_head, ids[0]);
        assert!(
            final_doc.title.ends_with("second edit after crash"),
            "unexpected recovered title: {}",
            final_doc.title
        );
        let published = read_task_doc(&code, &recovered.local_head, ids[1])
            .completion
            .unwrap();
        assert_eq!(published.summary, "second");
        assert_eq!(published.completed_at, second);
        assert_ne!(published.actor, first.actor);
    }

    #[test]
    fn sync_ref_export_refuses_added_path_excluded_by_committed_gitignore() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");

        // Commit a `.engram/.gitignore` rule excluding all new task JSON files
        // onto `refs/engram/data/engram-data` via peer fast-forward.
        let mut policy_paths = std::collections::BTreeMap::new();
        policy_paths.insert(".gitignore".to_owned(), Some(b"tasks/*.json\n".to_vec()));
        let policy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &policy_paths,
            ))
            .unwrap();
        let policy_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &policy_tree,
                &[&seed],
                "Commit restrictive .engram/.gitignore",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{policy_commit}:refs/heads/engram-data"),
            ],
        );

        // Sync pulls the committed `.engram/.gitignore` onto `refs/engram/data/engram-data`.
        let pulled = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(pulled.local_head, policy_commit);

        // Now add a brand-new task locally; ref-only export must refuse because
        // committed `.engram/.gitignore` excludes the newly added task path, and
        // both refs must stay unchanged.
        exchange.a.add("Ignored new task");
        let legacy_before = git_text(&code, &["rev-parse", "refs/heads/engram-data"]);
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("excluded by Git ignore rules"),
            "expected ignore refusal, got: {err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            policy_commit
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/heads/engram-data"]),
            legacy_before
        );
    }

    #[test]
    fn sync_clean_merge_with_invalid_binding_reports_inputs_and_retains_prepare_only() {
        use crate::domain::{AcceptanceBinding, VerificationKind, VerificationRequirement};

        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let code = exchange.code();
        let branch = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let mut base = exchange.tree.tasks[0].clone();
        base.acceptance = ["First", "Second", "Third", "Fourth"]
            .map(String::from)
            .into();
        let path = format!("tasks/{}.json", base.id.0);
        let changes = |doc: &crate::task_sync::TaskDocument| {
            std::collections::BTreeMap::from([(
                path.clone(),
                Some(crate::task_sync::pretty(doc).unwrap()),
            )])
        };
        let common = code.join(".git");
        let ancestor = commit_fixture_paths(
            code,
            &common,
            &seed,
            &[&seed],
            "Four criteria",
            &changes(&base),
        );

        // Both parents are valid. Git merges the distant lines, leaving a
        // fourth-position binding in a document with only three criteria.
        let mut local = base.clone();
        local.acceptance.remove(0);
        let local_tip = commit_fixture_paths_at_ref(
            code,
            private,
            &ancestor,
            &[&ancestor],
            "Drop first criterion",
            &changes(&local),
        );
        let mut incoming = base.clone();
        incoming.acceptance_bindings.push(AcceptanceBinding {
            criterion: 4,
            requirement: VerificationRequirement {
                check_kind: VerificationKind::Test,
                check_fingerprint: None,
            },
        });
        let peer = commit_fixture_paths(
            code,
            &common,
            &ancestor,
            &[&ancestor],
            "Bind last criterion",
            &changes(&incoming),
        );
        git_push(code, &["push", "origin", &format!("{peer}:{branch}")]);
        let run = |opts: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, opts, |_| {}))
        };
        let mut options = sync_options();
        options.no_push = false;
        let mut error = run(&options).unwrap_err();
        let conflict = error
            .downcast_mut::<FolderGitConflict>()
            .expect("expected FolderGitConflict");
        assert!(
            conflict
                .validation_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("binding position")),
            "{conflict}"
        );
        assert!(conflict.to_string().contains(&path));
        let mut json = Vec::new();
        conflict.write_json(&mut json).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            rows,
            vec![serde_json::json!({
                "task": base.id.0.to_string(),
                "operands_omitted": "metadata_only",
            })]
        );
        let cmp_dir = tempfile::tempdir().unwrap();
        let cmp_path = cmp_dir.path().join("invalid-binding-cmp");
        let mut cmp_out =
            crate::task_sync::folder_resolution::TaskComparisonOutput::new(cmp_path.clone());
        conflict.move_comparisons_to(&mut cmp_out);
        assert!(cmp_out.write().unwrap());
        let private_rows: Vec<serde_json::Value> = serde_json::from_slice(
            &std::fs::read(cmp_path.join("git_task_conflicts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(private_rows.len(), 1);
        assert_eq!(private_rows[0]["task"], base.id.0.to_string());
        for (name, expected) in [("base", &base), ("local", &local), ("incoming", &incoming)] {
            let actual: crate::task_sync::TaskDocument =
                serde_json::from_str(private_rows[0][name].as_str().unwrap()).unwrap();
            assert_eq!(&actual, expected);
        }
        let file = conflict.conflict_worktree().join(".engram").join(&path);
        let mut edited: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(edited.acceptance.len(), 3);
        assert_eq!(edited.acceptance_bindings[0].criterion, 4);

        // A failed prepare-only attempt binds even the original command.
        let mut resolve = sync_options();
        resolve.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let invalid = run(&resolve).unwrap_err();
        assert!(
            format!("{invalid:#}").contains("binding position"),
            "{invalid:#}"
        );
        edited.acceptance_bindings[0].criterion = 3;
        std::fs::write(&file, crate::task_sync::pretty(&edited).unwrap()).unwrap();
        resolve.no_push = false;
        let refusal = run(&resolve).unwrap_err();
        assert!(
            format!("{refusal:#}").contains("bound to `--no-push`"),
            "{refusal:#}"
        );
        assert_eq!(git_text(code, &["rev-parse", private]), local_tip);
        resolve.no_push = true;
        let receipt = run(&resolve).unwrap();
        assert!(!receipt.pushed);
        assert_eq!(git_text(&remote, &["rev-parse", branch]), peer);
        assert_eq!(read_task_doc(code, &receipt.local_head, base.id), edited);
    }

    #[test]
    fn sync_divergent_merge_cycle_refuses_before_cas_and_opens_editable_conflict() {
        check_merge_cycle(setup_migrated_sync_exchange(), false, false);
    }

    #[test]
    fn sync_legacy_shallow_validation_conflict_resolves_with_pinned_base() {
        check_merge_cycle(setup_migrated_sync_exchange(), false, true);
    }

    #[test]
    fn sync_checkout_fast_forward_opens_editable_cycle_on_migration_and_adoption() {
        check_merge_cycle(setup_sync_exchange_with_head(2), true, false);
        check_merge_cycle(setup_migrated_sync_exchange(), true, false);
    }

    fn check_merge_cycle(
        (exchange, marker, _, seed): (Exchange, PathBuf, PathBuf, String),
        fast_forward: bool,
        legacy_shallow: bool,
    ) {
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = if legacy_shallow {
            let tree = git_text(&code, &["show", "-s", "--format=%T", &seed]);
            let older = sync_runtime()
                .block_on(commit_tree_in(
                    &code,
                    &tree,
                    &[&seed],
                    "Parent below shallow boundary",
                ))
                .unwrap();
            let boundary = sync_runtime()
                .block_on(commit_tree_in(&code, &tree, &[&older], "Shallow boundary"))
                .unwrap();
            git_push(
                &code,
                &[
                    "push",
                    "origin",
                    &format!("{boundary}:refs/heads/engram-data"),
                ],
            );
            let enrolled = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap();
            assert_eq!(enrolled.local_head, boundary);
            exchange.git(&["merge", "--ff-only", &boundary]);
            std::fs::write(common_dir.join("shallow"), format!("{boundary}\n")).unwrap();
            let loose_parent = common_dir
                .join("objects")
                .join(&older[..2])
                .join(&older[2..]);
            std::fs::rename(loose_parent, exchange.root().join("shallow-parent")).unwrap();
            boundary
        } else {
            seed
        };

        // Peer makes task1 depend on task0 (valid on its own) and pushes.
        let mut peer_doc1 = read_task_doc(&code, &seed, ids[1]);
        peer_doc1.prerequisites.push(ids[0]);
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_doc1).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&seed],
                "Peer adds task1 after task0",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        if fast_forward {
            exchange.git(&["merge", "--ff-only", &peer_tip]);
        }

        // Local makes task0 depend on task1 (valid on its own, but combining the
        // two separate task files forms a prerequisite cycle!).
        exchange
            .a
            .service
            .work_update_on(
                Some(&ids[0].0.to_string()),
                crate::work_service::WorkUpdateInput::AddPrerequisite {
                    prerequisite: ids[1].0.to_string(),
                    idempotency_key: "cycle-local-after".into(),
                },
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap();

        let mut err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_mut::<FolderGitConflict>()
            .expect("expected FolderGitConflict for post-merge graph cycle");
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();
        // CAS must NOT have advanced `refs/engram/data/engram-data` to the invalid cycle.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_parent
        );
        assert!(conflict_wt.is_dir());

        // Neither file has unmerged Git stages. Inline JSON stays metadata-only,
        // while private comparison files carry readable operands and a durable decision ID.
        let mut json = Vec::new();
        conflict.write_json(&mut json).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            rows,
            ids.iter()
                .map(|id| serde_json::json!({
                    "task": id.0.to_string(),
                    "operands_omitted": "metadata_only",
                }))
                .collect::<Vec<_>>()
        );
        let cmp_dir = tempfile::tempdir().unwrap();
        let cmp_path = cmp_dir.path().join("cycle-cmp");
        let mut cmp_out =
            crate::task_sync::folder_resolution::TaskComparisonOutput::new(cmp_path.clone());
        conflict.move_comparisons_to(&mut cmp_out);
        assert!(cmp_out.write().unwrap());
        let private_rows: Vec<serde_json::Value> = serde_json::from_slice(
            &std::fs::read(cmp_path.join("git_task_conflicts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(private_rows.len(), 2);
        for (row, id) in private_rows.iter().zip(&ids) {
            assert_eq!(row["task"], id.0.to_string());
            for (side, commit) in [
                ("base", &seed),
                ("local", &local_parent),
                ("incoming", &peer_tip),
            ] {
                let doc: crate::task_sync::TaskDocument =
                    serde_json::from_str(row[side].as_str().unwrap()).unwrap();
                assert_eq!(doc, read_task_doc(&code, commit, *id));
            }
        }
        let mut state = load_conflict_state(
            &code,
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .unwrap();
        if legacy_shallow {
            let comparison = state.comparison.as_mut().unwrap();
            assert_eq!(comparison.validation_base.as_deref(), Some(seed.as_str()));
            assert!(comparison.shallow.is_some());
            let absent_history = sync_runtime().block_on(compute_data_merge(
                &code,
                &common_dir,
                &state.project_id,
                &state.branch,
                &local_parent,
                &peer_tip,
                MergeHistory::Recorded(None),
            ));
            assert!(absent_history.is_err());
            // Validation conflicts written before recorded_history
            // omitted the shallow boundary, even when one was in use.
            comparison.recorded_history = false;
            comparison.shallow = None;
            super::super::task_sync_conflict::save_conflict_state_atomic(&common_dir, &state)
                .unwrap();
        }
        let decisions = conflict_task_ids(&code, &state).unwrap();
        assert_eq!(decisions, ids.iter().copied().collect());

        // Taking the entire incoming tree breaks the cycle. A later edit
        // to task0 must invalidate that choice even with an empty diff.
        let mut newer = read_task_doc(&code, &peer_tip, ids[0]);
        newer.title.push_str(" advanced");
        let paths = std::collections::BTreeMap::from([(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&newer).unwrap()),
        )]);
        let tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_tip),
                &paths,
            ))
            .unwrap();
        let advanced = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &tree,
                &[&peer_tip],
                "New peer planning",
            ))
            .unwrap();
        let stale = sync_runtime()
            .block_on(check_resolution_tip(
                &code,
                &common_dir,
                &state.branch,
                &decisions,
                (&local_parent, &peer_tip),
                Some(&advanced),
                &peer_tip,
            ))
            .unwrap_err();
        assert!(stale.to_string().contains(&ids[0].0.to_string()));

        // Agent breaks the cycle by clearing task1's prerequisite in the isolated
        // conflict worktree and resolves via `--resolve-conflict`.
        let mut fixed_doc1 = read_task_doc(&code, &peer_tip, ids[1]);
        fixed_doc1.prerequisites.clear();
        std::fs::write(
            conflict_wt.join(format!(".engram/tasks/{}.json", ids[1].0)),
            crate::task_sync::pretty(&fixed_doc1).unwrap(),
        )
        .unwrap();
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
        if legacy_shallow {
            let claim = exchange.a.claim(ids[1], Utc::now());
            let refused = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &resolve_opts, |_| {}),
                )
                .unwrap_err();
            let message = format!("{refused:#}");
            assert!(
                message.contains("active_run") && message.contains(&claim.run_id.0.to_string()),
                "{message}"
            );
            assert_eq!(
                git_text(&code, &["rev-parse", &state.sync_ref]),
                local_parent
            );
            assert_eq!(
                std::fs::read(conflict_wt.join(format!(".engram/tasks/{}.json", ids[1].0)))
                    .unwrap(),
                crate::task_sync::pretty(&fixed_doc1).unwrap(),
            );
            exchange.a.release(&claim, Utc::now());
        }
        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert_ne!(receipt.local_head, local_parent);
        assert!(conflict_wt.is_dir() && !conflict_wt.join(".git").exists());
        if fast_forward {
            assert_eq!(
                git_text(&exchange.checkout, &["rev-parse", "HEAD"]),
                peer_tip
            );
            assert_eq!(
                read_task_doc(&code, &receipt.local_head, ids[0]).prerequisites,
                vec![ids[1]]
            );
            assert!(
                read_task_doc(&code, &receipt.local_head, ids[1])
                    .prerequisites
                    .is_empty()
            );
        }
    }

    #[test]
    fn sync_conflict_resolve_refuses_malformed_evidence_and_policy_markers_before_cas() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        let mut peer_doc = read_task_doc(&code, &seed, ids[0]);
        peer_doc.title = "Peer title for evidence admission test".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&seed],
                "Peer edit for validation test",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        exchange
            .a
            .rename(&ids[..1], "Local title for evidence admission test");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap();
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();

        // Resolve the task cleanly, but introduce (1) conflict markers in
        // `.engram/.gitattributes` and (2) an invalid `.engram/evidence/notes.txt`.
        let mut resolved = read_task_doc(&code, &local_parent, ids[0]);
        resolved.title = "Clean resolved task title".into();
        std::fs::write(
            conflict_wt.join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved).unwrap(),
        )
        .unwrap();
        let attr_path = conflict_wt.join(".engram/.gitattributes");
        std::fs::write(
            &attr_path,
            "<<<<<<<<<<<< HEAD\n* text=auto\n============\n>>>>>>>>>>>> peer\n",
        )
        .unwrap();

        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&conflict_id);
        let marker_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(format!("{marker_err:#}").contains("conflict markers"));
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_parent
        );
        std::fs::remove_file(&attr_path).unwrap();

        let bad_evidence = conflict_wt.join(".engram/evidence/notes.txt");
        std::fs::create_dir_all(bad_evidence.parent().unwrap()).unwrap();
        std::fs::write(&bad_evidence, "stray file").unwrap();
        let evidence_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            evidence_err.to_string().contains("evidence")
                || format!("{evidence_err:#}").contains("evidence")
                || format!("{evidence_err:#}").contains("unknown"),
            "unexpected evidence refusal: {evidence_err:#}"
        );
        // Sync ref must NEVER advance to the unimportable commit.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_parent
        );

        // Removing the invalid evidence directory allows clean resolution.
        std::fs::remove_dir_all(conflict_wt.join(".engram/evidence")).unwrap();
        let ok = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert_ne!(ok.local_head, local_parent);
        assert!(conflict_wt.is_dir() && !conflict_wt.join(".git").exists());
    }

    #[test]
    fn sync_ref_export_recovers_after_confirm_before_import_without_baseline_head_moved() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // Inject a failure AFTER SQLite commits the provisional `FolderDisk::Written`
        // export head (`confirm_sync_ref_export_parts`) and BEFORE the confirming
        // import commits.
        exchange.a.rename(&ids[..1], "edit before written crash");
        AFTER_EXPORT_CONFIRM_BEFORE_IMPORT.with(|slot| {
            slot.set(Some(Box::new(|| {
                anyhow::bail!("simulated crash after Written export head commit before import")
            })));
        });
        let crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated crash after Written export head"));
        let crashed_tip = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // Make another local edit to the same task before retrying sync.
        exchange.a.rename(&ids[..1], "edit after written crash");

        // Retry must reuse the existing `FolderDisk::Written` head ID cleanly
        // (no BaselineHeadMoved!), finish confirming `crashed_tip`, and then
        // export and push the follow-up edit.
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let recovered = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(recovered.pushed);
        assert_ne!(recovered.local_head, crashed_tip);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            recovered.local_head
        );
        let final_doc = read_task_doc(&code, &recovered.local_head, ids[0]);
        assert!(
            final_doc.title.ends_with("edit after written crash"),
            "unexpected title: {}",
            final_doc.title
        );
    }

    #[test]
    fn sync_divergent_merge_ignores_custom_merge_driver_configured_in_code_repo() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Commit a `.engram/.gitattributes` selecting a custom merge driver,
        // and configure that driver as `true` (always keep local side) in the
        // code repository's Git config.
        let mut attr_paths = std::collections::BTreeMap::new();
        attr_paths.insert(
            ".gitattributes".to_owned(),
            Some(b"*.json merge=ours-custom conflict-marker-size=12\n".to_vec()),
        );
        let attr_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &attr_paths,
            ))
            .unwrap();
        let attr_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &attr_tree,
                &[&seed],
                "Add custom merge driver attribute",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{attr_commit}:refs/heads/engram-data"),
            ],
        );
        run(
            &code,
            &["config", "--local", "merge.ours-custom.driver", "true"],
        );
        run(&code, &["config", "--local", "merge.default", "union"]);
        run(
            &code,
            &["config", "--local", "merge.verifySignatures", "true"],
        );
        let info_dir = common_dir.join("info");
        std::fs::create_dir_all(&info_dir).unwrap();
        std::fs::write(info_dir.join("attributes"), "* merge=union\n").unwrap();

        // Pull the attributes commit onto local sync ref.
        let pulled = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(pulled.local_head, attr_commit);

        // Now create genuinely conflicting edits to task0 on peer and local.
        let mut peer_doc = read_task_doc(&code, &attr_commit, ids[0]);
        peer_doc.title = "Peer conflicting title under custom driver".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&attr_commit),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&attr_commit],
                "Peer conflicting edit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );
        exchange
            .a
            .rename(&ids[..1], "Local conflicting title under custom driver");

        // Sync MUST ignore `merge.ours-custom.driver` and stop on conflict
        // rather than silently accepting the local side and dropping the peer edit.
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap_or_else(|| {
            panic!("custom merge driver must not bypass conflict detection, got: {err:#}")
        });
        assert!(conflict.conflict_worktree().is_dir());
    }

    #[test]
    fn sync_ref_adopts_clean_descendant_legacy_commit_and_refuses_stale_manual_import() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // Migrate and advance `refs/engram/data/engram-data` ahead of legacy `refs/heads/engram-data`.
        exchange.a.rename(&ids[..1], "ahead on sync ref");
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let sync_tip = synced.local_head;

        // Manual `import` from the stale `.engram-data` checkout must refuse cleanly.
        let stale_import_err = exchange
            .a
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                None,
                false,
                false,
                None,
                crate::work_service::task_sync_folder_counts::fixture_now(),
            )
            .unwrap_err();
        assert!(
            format!("{stale_import_err:#}").contains("behind the active sync reference"),
            "expected stale legacy import refusal, got: {stale_import_err:#}"
        );

        // Now fast-forward the legacy checkout to `sync_tip` and add a clean
        // manual commit on top (simulating a manual exchange in `.engram-data`).
        run(&exchange.checkout, &["merge", "--ff-only", &sync_tip]);
        let mut manual_doc = read_task_doc(&code, &sync_tip, ids[1]);
        manual_doc.title = "Manual commit on legacy branch".into();
        std::fs::write(
            exchange
                .checkout
                .join(format!(".engram/tasks/{}.json", ids[1].0)),
            crate::task_sync::pretty(&manual_doc).unwrap(),
        )
        .unwrap();
        exchange.commit("Manual descendant commit on legacy branch");
        let legacy_descendant = exchange.data().head_commit().unwrap().to_owned();
        assert_ne!(legacy_descendant, sync_tip);

        // Next `sync` cleanly adopts the descendant legacy commit onto `refs/engram/data/engram-data`.
        let adopted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(adopted.local_head, legacy_descendant);
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            legacy_descendant
        );
    }

    #[test]
    fn sync_conflict_resolution_removing_gitignore_admits_previously_ignored_task_file() {
        let (exchange, marker, _, seed) = setup_sync_exchange_with_head(2);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let new_task_id = crate::WorkId(uuid::Uuid::now_v7());
        let new_task_rel = format!("tasks/{}.json", new_task_id.0);

        // Commit `.engram/.gitignore` ignoring `tasks/<new_task_id>.json`.
        let mut ignore_paths = std::collections::BTreeMap::new();
        ignore_paths.insert(
            ".gitignore".to_owned(),
            Some(format!("{new_task_rel}\n").into_bytes()),
        );
        let ignore_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&seed),
                &ignore_paths,
            ))
            .unwrap();
        let ignore_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &ignore_tree,
                &[&seed],
                "Ignore specific new task path",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{ignore_commit}:refs/heads/engram-data"),
            ],
        );
        let pulled = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(pulled.local_head, ignore_commit);

        // Create a divergent conflict on task0.
        let mut peer_doc = read_task_doc(&code, &ignore_commit, ids[0]);
        peer_doc.title = "Peer title before gitignore removal".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&ignore_commit),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&ignore_commit],
                "Peer conflict edit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );
        exchange
            .a
            .rename(&ids[..1], "Local title before gitignore removal");

        let mut open_push_opts = sync_options();
        open_push_opts.no_push = false;
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &open_push_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

        // Resolve task0, REMOVE `.engram/.gitignore`, and add the task file
        // that had previously been excluded by `.engram/.gitignore`.
        let mut resolved_task0 = read_task_doc(&code, &ignore_commit, ids[0]);
        resolved_task0.title = "Resolved title without gitignore".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(conflict.conflict_worktree().join(".engram/.gitignore")).unwrap();
        let mut added_doc = read_task_doc(&code, &ignore_commit, ids[1]);
        added_doc.id = new_task_id;
        added_doc.title = "Newly admitted task after removing gitignore".into();
        added_doc.parent_id = None;
        added_doc.prerequisites.clear();
        added_doc.superseded_by = None;
        added_doc.blockers.clear();
        added_doc.notes.clear();
        added_doc.activity.clear();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/{new_task_rel}")),
            crate::task_sync::pretty(&added_doc).unwrap(),
        )
        .unwrap();

        let mut resolve_opts = sync_options();
        resolve_opts.no_push = false;
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert!(resolved.pushed);
        let published_added = read_task_doc(&code, &resolved.local_head, new_task_id);
        assert_eq!(
            published_added.title,
            "Newly admitted task after removing gitignore"
        );
    }

    #[test]
    fn sync_fast_forward_delta_admission_rejects_invalid_incoming_commit_before_cas() {
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Publish a remote fast-forward commit whose modified task references a
        // non-existent parent_id, leaving local SQLite unchanged.
        let mut broken_doc = read_task_doc(&code, &base_tip, ids[0]);
        broken_doc.parent_id = Some(crate::WorkId(uuid::Uuid::now_v7()));
        let mut bad_paths = std::collections::BTreeMap::new();
        bad_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&broken_doc).unwrap()),
        );
        let bad_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &bad_paths,
            ))
            .unwrap();
        let bad_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &bad_tree,
                &[&base_tip],
                "Invalid fast-forward with dangling parent",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{bad_commit}:refs/heads/engram-data"),
            ],
        );

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("parent")
                || format!("{err:#}").contains("missing")
                || format!("{err:#}").contains("pre-CAS"),
            "expected pre-CAS delta admission refusal, got: {err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            base_tip,
            "sync_ref must not advance on a rejected fast-forward commit"
        );
    }

    #[test]
    fn sync_fast_forward_delta_admission_rejects_prerequisite_cycle_and_over_depth_before_cas() {
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // 1) Publish a valid fast-forward where `ids[0]` requires `ids[1]`, and sync it cleanly.
        let mut a_doc = read_task_doc(&code, &base_tip, ids[0]);
        a_doc.prerequisites = vec![ids[1]];
        let mut step1_paths = std::collections::BTreeMap::new();
        step1_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&a_doc).unwrap()),
        );
        let step1_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &step1_paths,
            ))
            .unwrap();
        let step1_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &step1_tree,
                &[&base_tip],
                "Task 0 requires task 1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{step1_commit}:refs/heads/engram-data"),
            ],
        );
        let synced1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(synced1.local_head, step1_commit);

        // 2) Publish a fast-forward changing ONLY `ids[1]` to require `ids[0]`
        // (creating a 2-node prerequisite cycle with unchanged `ids[0]`).
        let mut b_doc = read_task_doc(&code, &step1_commit, ids[1]);
        b_doc.prerequisites = vec![ids[0]];
        let mut cycle_paths = std::collections::BTreeMap::new();
        cycle_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&b_doc).unwrap()),
        );
        let cycle_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&step1_commit),
                &cycle_paths,
            ))
            .unwrap();
        let cycle_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &cycle_tree,
                &[&step1_commit],
                "Introduce prerequisite cycle on task 1 only",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{cycle_commit}:refs/heads/engram-data"),
            ],
        );
        let cycle_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{cycle_err:#}").to_lowercase().contains("cycle"),
            "expected specific prerequisite cycle refusal before CAS, got: {cycle_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            step1_commit,
            "sync_ref must remain at step1_commit after prerequisite-cycle refusal"
        );

        // 3) Over-depth new child on top of a valid depth-4 chain: build a valid
        // depth-4 chain (ids[1] -> n1 -> n2 -> n3 -> n4, depth 4), sync cleanly,
        // then add a brand-new task `n5` under unchanged `n4` (depth 5 > MAX_WORK_DEPTH = 4).
        let template = read_task_doc(&code, &step1_commit, ids[1]);
        let mut chain_paths = std::collections::BTreeMap::new();
        let mut prev = ids[1];
        for idx in 1..=4 {
            let child_id = crate::WorkId(uuid::Uuid::now_v7());
            let mut child = template.clone();
            child.id = child_id;
            child.title = format!("Depth chain node {idx}");
            child.parent_id = Some(prev);
            child.prerequisites.clear();
            child.superseded_by = None;
            child.blockers.clear();
            child.notes.clear();
            child.activity.clear();
            chain_paths.insert(
                format!("tasks/{}.json", child_id.0),
                Some(crate::task_sync::pretty(&child).unwrap()),
            );
            prev = child_id;
        }
        let leaf_n4 = prev;
        let chain_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&step1_commit),
                &chain_paths,
            ))
            .unwrap();
        let chain_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &chain_tree,
                &[&step1_commit],
                "Add valid depth-4 task chain",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "--force",
                "origin",
                &format!("{chain_commit}:refs/heads/engram-data"),
            ],
        );
        let synced2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(synced2.local_head, chain_commit);

        // Now add ONLY a brand-new task `n5` with `parent_id = Some(leaf_n4)`:
        // adding a new task is admissible by the incremental importer, so the
        // sole refusal cause is exceeding MAX_WORK_DEPTH = 4.
        let deep_id = crate::WorkId(uuid::Uuid::now_v7());
        let mut deep_doc = template;
        deep_doc.id = deep_id;
        deep_doc.title = "Depth-5 task exceeding MAX_WORK_DEPTH".into();
        deep_doc.parent_id = Some(leaf_n4);
        deep_doc.prerequisites.clear();
        deep_doc.superseded_by = None;
        deep_doc.blockers.clear();
        deep_doc.notes.clear();
        deep_doc.activity.clear();
        let mut depth_paths = std::collections::BTreeMap::new();
        depth_paths.insert(
            format!("tasks/{}.json", deep_id.0),
            Some(crate::task_sync::pretty(&deep_doc).unwrap()),
        );
        let depth_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&chain_commit),
                &depth_paths,
            ))
            .unwrap();
        let depth_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &depth_tree,
                &[&chain_commit],
                "Add depth-5 child exceeding hierarchy depth limit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{depth_commit}:refs/heads/engram-data"),
            ],
        );
        let depth_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{depth_err:#}").to_lowercase().contains("depth"),
            "expected specific over-depth refusal before CAS, got: {depth_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            chain_commit,
            "sync_ref must remain at chain_commit after over-depth refusal"
        );
    }

    #[test]
    fn sync_redisplays_original_stages_after_deepening_the_checkout() {
        let (exchange, marker, _, base) = setup_migrated_sync_exchange();
        let code = exchange.code();
        let common = code.join(".git");
        let task = &exchange.tree.tasks[0];
        let rename = |parent: &str, title: &str| {
            let mut edited = task.clone();
            edited.title = title.to_owned();
            commit_fixture_paths(
                code,
                &common,
                parent,
                &[parent],
                title,
                &[(
                    format!("tasks/{}.json", edited.id.0),
                    Some(crate::task_sync::pretty(&edited).unwrap()),
                )]
                .into(),
            )
        };
        let publish = |tip: &str| {
            git_push(
                code,
                &["push", "origin", &format!("{tip}:refs/heads/engram-data")],
            )
        };
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let shared = rename(&base, "Shared revision");
        publish(&shared);
        assert_eq!(sync().unwrap().local_head, shared);

        // The peer descends from shared through boundary, and also has
        // a second path to base. Only the latter is visible at opening.
        let boundary = rename(&shared, "Peer revision");
        let incoming = commit_fixture_paths(
            code,
            &common,
            &boundary,
            &[&boundary, &base],
            "Peer merge",
            &std::collections::BTreeMap::new(),
        );
        publish(&incoming);
        let shallow = common.join("shallow");
        std::fs::write(&shallow, format!("{boundary}\n")).unwrap();
        assert_eq!(git_text(code, &["merge-base", &shared, &incoming]), base);
        let comparison = |label: &str| {
            let mut error = sync().unwrap_err();
            let conflict = error
                .downcast_mut::<FolderGitConflict>()
                .expect("expected FolderGitConflict");
            let mut inline_stages = Vec::new();
            conflict.write_json(&mut inline_stages).unwrap();
            let inline_text = String::from_utf8(inline_stages).unwrap();
            assert!(
                inline_text.contains("\"operands_omitted\":\"metadata_only\"")
                    && !inline_text.contains("Shared revision")
                    && !inline_text.contains("Peer revision"),
                "{inline_text}"
            );
            let cmp_dir = tempfile::tempdir().unwrap();
            let cmp_path = cmp_dir.path().join(label);
            let mut cmp_out =
                crate::task_sync::folder_resolution::TaskComparisonOutput::new(cmp_path.clone());
            conflict.move_comparisons_to(&mut cmp_out);
            assert!(cmp_out.write().unwrap());
            let private_stages =
                std::fs::read_to_string(cmp_path.join("git_task_conflicts.json")).unwrap();
            (conflict.conflict_id().to_owned(), private_stages)
        };
        let first = comparison("before-deepen");
        assert!(
            first.1.contains("Shared revision") && first.1.contains("Peer revision"),
            "{first:?}"
        );
        std::fs::remove_file(shallow).unwrap();
        assert_eq!(git_text(code, &["merge-base", &shared, &incoming]), shared);
        assert_eq!(comparison("after-deepen"), first);

        // The same parent topology can back a completion refusal. A
        // pinned opening retains the old base, but a legacy validation
        // record cannot prove it after the hidden path becomes visible.
        let mut state = load_conflict_state(
            code,
            &common,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .unwrap();
        let saved = state.comparison.as_mut().unwrap();
        saved.validation_base = Some(base.clone());
        saved.unsupported_completion_task = Some(task.id);
        assert_eq!(
            sync_runtime()
                .block_on(completion_bases(&common, &state))
                .unwrap(),
            [base]
        );
        state.comparison.as_mut().unwrap().shallow = None;
        let error = sync_runtime()
            .block_on(completion_bases(&common, &state))
            .unwrap_err();
        let reason = error.to_string();
        assert!(reason.contains("original shallow boundary"), "{reason}");
        assert!(reason.contains(&state.conflict_id) && reason.contains(&task.id.0.to_string()));
        assert!(reason.contains("--keep-files"));
    }

    #[test]
    fn sync_conflict_opening_interruption_preserves_pin_refuses_resolve_and_allows_abort() {
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Adoption commits task1 before the later conflict on task0.
        run(&exchange.checkout, &["merge", "--ff-only", &base_tip]);
        let mut earlier = read_task_doc(&code, &base_tip, ids[1]);
        earlier.title = "Earlier arrival".into();
        std::fs::write(
            exchange
                .checkout
                .join(format!(".engram/tasks/{}.json", ids[1].0)),
            crate::task_sync::pretty(&earlier).unwrap(),
        )
        .unwrap();
        exchange.commit("Earlier arrival");
        let base_tip = exchange.data().head_commit().unwrap().to_owned();

        // Create a divergent conflict on task0.
        let mut peer_doc = read_task_doc(&code, &base_tip, ids[0]);
        peer_doc.title = "Peer title for interrupted opening".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&base_tip],
                "Peer conflict commit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );
        exchange
            .a
            .rename(&ids[..1], "Local title for interrupted opening");

        // SQLite has already committed the earlier arrival when the
        // process stops before there is any conflict state to recover.
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_PERSIST.set(Some(Box::new(
            || bail!("interrupted before saving opening"),
        )));
        let first = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{first:#}").contains("interrupted before saving opening"),
            "{first:#}"
        );
        assert_eq!(exchange.a.title(ids[1]), "Earlier arrival");
        assert!(
            load_conflict_state(
                &code,
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data"
            )
            .unwrap()
            .is_none()
        );

        // Interrupt again, this time just after persisting Opening.
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN.set(
            Some(Box::new(|| {
                bail!("simulated crash during conflict opening")
            })),
        );
        let open_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let report = format!("{open_err:#}");
        assert!(
            report.contains("simulated crash during conflict opening"),
            "{report}"
        );
        assert!(
            report.contains(&base_tip)
                && report.matches(&format!("task {}", ids[1].0)).count() == 1,
            "{report}"
        );
        assert!(!report.contains(&format!("task {}", ids[0].0)), "{report}");

        let state = load_conflict_state(
            &code,
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .expect("Opening state must be persisted before directory exposure");
        assert_eq!(state.phase, ConflictPhase::Opening);
        assert!(state.conflict_worktree.is_dir());

        // Ordinary sync refuses with the interrupted-opening message and keeps the incoming pin.
        let ordinary_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{ordinary_err:#}").contains("did not finish materializing"),
            "expected interrupted-opening refusal, got: {ordinary_err:#}"
        );
        let report = format!("{ordinary_err:#}");
        assert!(
            report.contains(&base_tip) && report.contains(&format!("task {}", ids[1].0)),
            "{report}"
        );
        assert!(!report.contains(&format!("task {}", ids[0].0)), "{report}");
        let pins = git_text(
            &code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pins.contains(&state.conflict_id),
            "incoming pin ref must survive sweep while Opening conflict exists: {pins}"
        );

        // `--resolve-conflict` must refuse on `ConflictPhase::Opening`.
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(&state.conflict_id);
        let resolve_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{resolve_err:#}").contains("did not finish materializing"),
            "expected resolve refusal on Opening conflict, got: {resolve_err:#}"
        );

        // `--abort-conflict --discard-edits` cleans up state, pin, and directory.
        let mut abort_opts = sync_options();
        abort_opts.conflict_action = SyncConflictAction::Abort {
            id: &state.conflict_id,
            mode: crate::work_service::AbortConflictMode::DiscardEdits,
        };
        let aborted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &abort_opts, |_| {}),
            )
            .unwrap();
        let journal = ImportJournal::new(
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
            &exchange.a.service.folder_write_owner().unwrap(),
        );
        assert!(journal.read().unwrap().is_empty());
        assert!(!aborted.pushed);
        assert!(!state.conflict_worktree.exists());
        assert!(
            load_conflict_state(
                &code,
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data",
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn sync_refuses_linked_code_worktree_marker() {
        let (exchange, _marker, _) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();
        let linked = code.parent().unwrap().join("linked-code");
        let linked_plain = git::plain_path(&linked).unwrap();
        run(
            &code,
            &[
                "worktree",
                "add",
                "--detach",
                linked_plain.to_str().unwrap(),
                "HEAD",
            ],
        );
        let linked_marker = linked.join(".engram-project");
        std::fs::write(&linked_marker, &exchange.tree.project.project_id.0).unwrap();

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&linked_marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("not a linked Git worktree"),
            "expected linked code worktree refusal, got: {err:#}"
        );
    }

    #[test]
    fn sync_export_intent_recovery_drops_stale_intent_when_planned_commit_missing() {
        let (exchange, marker, _, initial_head) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let lookup = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        let (_, head) = exchange
            .a
            .service
            .task_sync_folder_head(&lookup, Utc::now())
            .unwrap()
            .unwrap();

        // Simulate a stale export intent whose planned commit was never
        // published and has since been pruned by Git GC.
        let stale_intent = SyncExportIntent {
            schema_version: 1,
            owner: exchange.a.service.folder_write_owner().unwrap(),
            project_id: exchange.tree.project.project_id.clone(),
            branch: "engram-data".to_owned(),
            sync_ref: sync_ref_name("engram-data"),
            parent_oid: initial_head.clone(),
            planned_commit_oid: "0000000000000000000000000000000000000001".to_owned(),
            next_head: head,
            task_bytes: 0,
            changed_ids: Vec::new(),
            include_memories: false,
            confirming_holds: BTreeSet::new(),
        };
        save_export_intent_atomic(&common_dir, &stale_intent).unwrap();

        let recovered = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(recovered.local_head, initial_head);
        assert!(
            load_export_intent(
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data"
            )
            .unwrap()
            .is_none(),
            "stale export intent with missing planned commit must be cleaned up"
        );
    }

    #[test]
    fn sync_conflict_resolve_refuses_memory_referencing_deleted_task_before_cas() {
        let (exchange, marker, _, base_tip) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Peer adds a new task T and an active project memory whose retirement
        // target is `local:T`, while also editing `ids[0]` to conflict with local.
        let peer_task_id = crate::WorkId(uuid::Uuid::now_v7());
        let mut peer_task = read_task_doc(&code, &base_tip, ids[1]);
        peer_task.id = peer_task_id;
        peer_task.title = "Peer task referenced by memory".into();
        peer_task.parent_id = None;
        peer_task.prerequisites.clear();
        peer_task.superseded_by = None;
        peer_task.blockers.clear();
        peer_task.notes.clear();
        peer_task.activity.clear();

        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();

        // Build a valid canonical memory key history retiring with `local:peer_task_id`.
        let work_ref = format!("w-{}", &peer_task_id.0.simple().to_string()[20..]);
        let target = crate::domain::ProjectMemoryRetiringTarget::Local {
            work_id: peer_task_id,
            work_ref,
        };
        let rev_id = crate::ObjectId::mint();
        let body = "Remember to revisit peer task".to_owned();
        let body_sha256 = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes())
        );
        let revision = crate::task_sync::memories::Revision {
            provenance: crate::task_sync::memories::ImportProvenance {
                format: crate::task_sync::memories::FORMAT.to_owned(),
                project_id: exchange.tree.project.project_id.clone(),
                key: "peer-target-note".to_owned(),
                revision_id: rev_id.clone(),
                previous: None,
                body_sha256,
                retiring_target: Some(target),
                source_clear: false,
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/tester".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "record note tied to peer task".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
            body,
        };
        let head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": exchange.tree.project.project_id,
            "key": "peer-target-note",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev_id.clone()],
            },
        });
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        peer_paths.insert(
            format!("tasks/{}.json", peer_task_id.0),
            Some(crate::task_sync::pretty(&peer_task).unwrap()),
        );
        peer_paths.insert(
            "memories/peer-target-note/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head).unwrap()),
        );
        peer_paths.insert(
            format!("memories/peer-target-note/{rev_id}.json"),
            Some(serde_json::to_vec_pretty(&revision).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&base_tip],
                "Peer adds task T, memory retiring with T, and edits task0",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Local edits task0 to cause a genuine divergent conflict.
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

        // Resolver fixes task0's conflict markers, keeps the peer's active
        // memory, and DELETES `peer_task_id` from `.engram/tasks/`.
        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        let peer_task_file = conflict
            .conflict_worktree()
            .join(format!(".engram/tasks/{}.json", peer_task_id.0));
        let saved_peer_task_bytes = std::fs::read(&peer_task_file).unwrap();
        std::fs::remove_file(&peer_task_file).unwrap();

        let local_before_resolve = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let resolve_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{resolve_err:#}").contains("retirement target")
                || format!("{resolve_err:#}").contains("peer-target-note"),
            "expected pre-CAS refusal for memory naming deleted task, got: {resolve_err:#}"
        );
        // `sync_ref` MUST NOT advance on the rejected resolution, and no
        // Publishing state should trap recovery.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before_resolve
        );

        // Restoring task T lets `--resolve-conflict` succeed cleanly!
        std::fs::write(&peer_task_file, saved_peer_task_bytes).unwrap();
        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert_ne!(resolved.local_head, local_before_resolve);
    }

    #[test]
    fn sync_conflict_resolve_applies_an_independent_title_to_a_claimed_task() {
        let (exchange, marker, remote) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let (receiver_exchange, receiver_marker, _) = setup_sync_exchange();
        run(
            receiver_exchange.code(),
            &["remote", "set-url", "origin", &git_config_path(&remote)],
        );
        let receiver = open_peer_service(
            receiver_exchange.root(),
            &exchange.tree.project.project_id,
            "receiver",
            &receiver_exchange.data(),
        );

        // The local claim stays live while both sides publish their planning.
        let claim = exchange.a.claim(ids[1], Utc::now());
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

        let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
        store
            .revise_work(
                &crate::ReviseWorkRequest {
                    work_id: ids[1],
                    expected_revision: claim.accepted_work_revision,
                    patch: crate::WorkRevisionPatch {
                        priority: Some(0),
                        ..Default::default()
                    },
                    authority: crate::WorkPlanningAuthority::Claim {
                        run_id: claim.run_id,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                    },
                    actor: crate::ActorContext {
                        session_id: Some(claim.holder.clone()),
                        ..exchange
                            .a
                            .service
                            .actor("test", "Revise the claimed task locally")
                    },
                    idempotency_key: "revise-local-priority".into(),
                    updated_at: Utc::now(),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let claim = store.current_work_claim(ids[1]).unwrap().unwrap();

        // Both sides edit ids[0]. On ids[1], the peer's title merges
        // automatically beside the priority already accepted here.
        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer edit on claimed task1".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&base_tip],
                "Peer edits task0 and claimed task1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Local edits ids[0] and syncs -> isolated conflict on ids[0].
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));
        let automatic: crate::task_sync::TaskDocument = serde_json::from_slice(
            &std::fs::read(
                conflict
                    .conflict_worktree()
                    .join(format!(".engram/tasks/{}.json", ids[1].0)),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(automatic.title, peer_task1.title);
        assert_eq!(automatic.priority, 0);

        // Resolver fixes ids[0]'s conflict markers while leaving peer's edit to
        // locally claimed ids[1] in the conflict tree.
        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();

        let local_before_resolve = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        let mut resolve_opts = push_opts;
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let before_item = store.get_work_item(ids[1]).unwrap();
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| {
                bail!("stop before committing the admitted title")
            })));
        });
        let interrupted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{interrupted:#}").contains("stop before committing the admitted title"),
            "{interrupted:#}"
        );
        assert_eq!(
            store.get_work_item(ids[1]).unwrap().title,
            before_item.title
        );
        assert_eq!(
            store.current_work_claim(ids[1]).unwrap(),
            Some(claim.clone())
        );

        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert_ne!(resolved.local_head, local_before_resolve);
        assert_eq!(exchange.a.title(ids[0]), resolved_task0.title);
        assert_eq!(exchange.a.title(ids[1]), peer_task1.title);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            resolved.local_head
        );
        let item = store.get_work_item(ids[1]).unwrap();
        let retained = store.current_work_claim(ids[1]).unwrap().unwrap();
        assert_eq!(item.priority, 0);
        assert_eq!(item.active_run_id, Some(claim.run_id));
        assert_eq!(item.acceptance, before_item.acceptance);
        assert_eq!(item.acceptance_bindings, before_item.acceptance_bindings);
        assert_eq!(retained.accepted_work_revision, item.revision);
        assert!(item.revision > claim.accepted_work_revision);
        assert_eq!(
            retained,
            crate::domain::WorkClaim {
                accepted_work_revision: item.revision,
                revision: claim.revision + 1,
                ..claim
            }
        );
        let pulled = sync_runtime()
            .block_on(receiver.sync_task_folder(&receiver_marker, &sync_options(), |_| {}))
            .unwrap();
        assert_eq!(pulled.local_head, resolved.local_head);
        let peer = receiver.read_store_at(Utc::now()).unwrap();
        assert_eq!(
            peer.get_work_item(ids[0]).unwrap().title,
            resolved_task0.title
        );
        let peer_item = peer.get_work_item(ids[1]).unwrap();
        assert_eq!(peer_item.title, peer_task1.title);
        assert_eq!(peer_item.priority, 0);
        assert!(peer.current_work_claim(ids[1]).unwrap().is_none());
    }

    #[test]
    fn sync_fast_forward_refuses_deleted_task_referenced_by_unchanged_active_memory() {
        let (exchange, marker, _, base_tip) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Peer publishes a removable standalone task T plus an active project
        // memory whose local retirement target is T, and local fast-forwards to
        // that commit so local SQLite matches baseline.
        let peer_task_id = crate::WorkId(uuid::Uuid::now_v7());
        let mut peer_task = read_task_doc(&code, &base_tip, ids[1]);
        peer_task.id = peer_task_id;
        peer_task.title = "Removable task referenced by memory".into();
        peer_task.parent_id = None;
        peer_task.prerequisites.clear();
        peer_task.superseded_by = None;
        peer_task.blockers.clear();
        peer_task.notes.clear();
        peer_task.activity.clear();

        let work_ref = format!("w-{}", &peer_task_id.0.simple().to_string()[20..]);
        let target = crate::domain::ProjectMemoryRetiringTarget::Local {
            work_id: peer_task_id,
            work_ref,
        };
        let rev_id = crate::ObjectId::mint();
        let body = "Memory pinned to standalone task".to_owned();
        let body_sha256 = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes())
        );
        let revision = crate::task_sync::memories::Revision {
            provenance: crate::task_sync::memories::ImportProvenance {
                format: crate::task_sync::memories::FORMAT.to_owned(),
                project_id: exchange.tree.project.project_id.clone(),
                key: "ff-target-note".to_owned(),
                revision_id: rev_id.clone(),
                previous: None,
                body_sha256,
                retiring_target: Some(target),
                source_clear: false,
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/tester".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "record note tied to removable task".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
            body,
        };
        let head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": exchange.tree.project.project_id,
            "key": "ff-target-note",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev_id.clone()],
            },
        });
        let mut add_paths = std::collections::BTreeMap::new();
        add_paths.insert(
            format!("tasks/{}.json", peer_task_id.0),
            Some(crate::task_sync::pretty(&peer_task).unwrap()),
        );
        add_paths.insert(
            "memories/ff-target-note/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head).unwrap()),
        );
        add_paths.insert(
            format!("memories/ff-target-note/{rev_id}.json"),
            Some(serde_json::to_vec_pretty(&revision).unwrap()),
        );
        let add_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &add_paths,
            ))
            .unwrap();
        let tip_with_target = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &add_tree,
                &[&base_tip],
                "Peer adds task T and active memory naming T",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{tip_with_target}:refs/heads/engram-data"),
            ],
        );
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(synced.local_head, tip_with_target);

        // Now peer pushes a fast-forward descendant that DELETES task T while
        // leaving `.engram/memories/` completely unchanged.
        let mut del_paths = std::collections::BTreeMap::new();
        del_paths.insert(format!("tasks/{}.json", peer_task_id.0), None);
        let del_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&tip_with_target),
                &del_paths,
            ))
            .unwrap();
        let bad_ff = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &del_tree,
                &[&tip_with_target],
                "Peer deletes task T while keeping active memory naming T",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{bad_ff}:refs/heads/engram-data"),
            ],
        );

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("retirement target")
                || format!("{err:#}").contains("ff-target-note"),
            "expected pre-CAS fast-forward refusal for deleted retirement target, got: {err:#}"
        );
        // `sync_ref` MUST NOT advance to the unimportable fast-forward commit.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            tip_with_target
        );
    }

    #[test]
    fn sync_written_export_keeps_the_replay_basis_after_an_interrupted_merge() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let branch = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let task = &exchange.tree.tasks[1];
        let removed = format!("tasks/{}.json", task.id.0);
        let deletion = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &seed,
            &[&seed],
            "Remove B",
            &[(removed.clone(), None)].into(),
        );
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        exchange.a.rename(&ids[..1], "local");
        super::super::task_sync_conflict::AFTER_DIVERGENT_MERGE_CAS.with(|slot| {
            slot.set(Some(Box::new(|| bail!("interrupted merge"))));
        });
        let crash = sync().unwrap_err();
        assert!(
            format!("{crash:#}").contains("interrupted merge"),
            "{crash:#}"
        );
        let merge = git_text(exchange.code(), &["rev-parse", private]);
        let predecessor = git_text(exchange.code(), &["rev-parse", &format!("{merge}^1")]);
        exchange.git(&["merge", "--ff-only", &predecessor]);
        exchange.a.rename(&ids[..1], "manual");
        let profile = crate::work_service::task_sync_folder_counts::profile();
        exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile, false, None, Utc::now())
            .unwrap();
        let (_, head) = exchange
            .a
            .service
            .task_sync_folder_head(&profile, Utc::now())
            .unwrap()
            .unwrap();
        assert!(matches!(head.disk, crate::storage::FolderDisk::Written { .. }) && !head.rewritten);
        let restored = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &deletion,
            &[&deletion],
            "Restore B",
            &[(removed, Some(crate::task_sync::pretty(task).unwrap()))].into(),
        );
        let receipt = sync().unwrap();
        assert!(!receipt.pushed);
        assert_eq!(exchange.a.title(task.id), task.title);
        assert_eq!(exchange.a.title(ids[0]), "task 0 local manual");
        assert_eq!(
            read_task_doc(exchange.code(), &receipt.local_head, task.id).id,
            task.id
        );
        assert_eq!(git_text(&remote, &["rev-parse", branch]), restored);
        assert_eq!(sync().unwrap().local_head, receipt.local_head);
    }

    #[test]
    fn sync_only_decodes_the_restoring_descendant_on_migration_and_adoption() {
        for (exchange, marker, remote, base) in [
            setup_sync_exchange_with_head(2),
            setup_memory_sync_exchange(),
        ] {
            let restored = &exchange.tree.tasks[1];
            let unchanged = exchange.tree.tasks[0].id;
            let code = exchange.code();
            let branch = "refs/heads/engram-data";
            let path = format!("tasks/{}.json", restored.id.0);
            let original = run(code, &["show", &format!("{base}:.engram/{path}")]);
            let deletion = commit_fixture_paths(
                code,
                &code.join(".git"),
                &base,
                &[&base],
                "Remove task in the attached checkout",
                &[(path.clone(), None)].into(),
            );
            git_push(code, &["push", "origin", &format!("{deletion}:{branch}")]);
            exchange.git(&["merge", "--ff-only", &deletion]);
            let incoming = commit_fixture_paths_at_ref(
                &remote,
                branch,
                &deletion,
                &[&deletion],
                "Restore the original task tree",
                &[(path, Some(original))].into(),
            );

            crate::task_sync::folder_counts::start();
            let result = sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ));
            let visits = crate::task_sync::folder_counts::finish();
            assert_eq!(result.unwrap().local_head, incoming);
            assert_eq!(git_text(code, &["rev-parse", branch]), deletion);
            assert_eq!(exchange.a.title(restored.id), restored.title);
            assert_eq!(
                visits.decoded.iter().filter(|id| **id == unchanged).count(),
                1,
                "{visits:?}"
            );
        }
    }

    #[test]
    fn sync_divergent_checkout_reuses_admission_for_the_same_merged_tree() {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let tasks = &exchange.tree.tasks;
        let mut peer = tasks[0].clone();
        peer.title = "Independent remote edit".into();
        let path = format!("tasks/{}.json", peer.id.0);
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base,
            &[&base],
            "Edit A",
            &[(path, Some(crate::task_sync::pretty(&peer).unwrap()))].into(),
        );
        exchange.git(&["rm", "--", &format!(".engram/tasks/{}.json", tasks[1].id.0)]);
        exchange.commit("Remove B");
        let local = git_text(&exchange.checkout, &["rev-parse", "HEAD"]);
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        // A version refusal at the final merge would already have retired B.
        NEXT_SYNC_GIT_VERSION.set(Some(b"git version 2.42.9\n"));
        let error = sync().unwrap_err();
        assert!(format!("{error:#}").contains("found Git 2.42"), "{error:#}");
        assert_eq!(exchange.a.title(tasks[1].id), tasks[1].title);
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(
                    exchange.code(),
                    "refs/engram/data/engram-data"
                ))
                .unwrap()
                .is_none()
        );

        crate::task_sync::folder_counts::start();
        let receipt = sync().unwrap();
        let visits = crate::task_sync::folder_counts::finish();
        assert_eq!(
            git_text(
                exchange.code(),
                &["show", "-s", "--format=%P", &receipt.local_head]
            ),
            format!("{local} {incoming}")
        );
        assert_eq!(exchange.a.title(peer.id), peer.title);
        // C is decoded once for the migration and once for the combined
        // tree, with no third read when that same tree is published.
        assert_eq!(
            visits
                .decoded
                .iter()
                .filter(|id| **id == tasks[2].id)
                .count(),
            2,
            "{visits:?}"
        );
    }

    #[test]
    fn sync_divergent_checkout_removal_preserves_the_competing_task_before_import() {
        for ((exchange, marker, remote, base), delete) in [
            (setup_sync_exchange_with_head(2), false),
            (setup_migrated_sync_exchange(), false),
            (setup_migrated_sync_exchange(), true),
        ] {
            let code = exchange.code();
            let branch = "refs/heads/engram-data";
            let private = "refs/engram/data/engram-data";
            let prior = || {
                sync_runtime()
                    .block_on(resolve_ref_oid(code, private))
                    .unwrap()
            };
            let initial = prior();
            let task = &exchange.tree.tasks[1];
            let path = format!("tasks/{}.json", task.id.0);
            exchange.git(&["rm", "--", &format!(".engram/{path}")]);
            exchange.commit("Remove B in attached checkout");
            let deletion = git_text(code, &["rev-parse", branch]);
            let mut peer = task.clone();
            peer.title = "Peer still needs B".into();
            if delete {
                peer.lifecycle = crate::WorkLifecycle::Completed;
                peer.completion = Some(crate::task_sync::SharedCompletion {
                    actor: crate::task_sync::SharedActor {
                        actor_id: "peer".into(),
                        actor_kind: "test_agent".into(),
                    },
                    completed_at: Utc::now(),
                    summary: "Peer finished B".into(),
                });
            }
            let edits = [(path.clone(), Some(crate::task_sync::pretty(&peer).unwrap()))].into();
            let incoming =
                commit_fixture_paths_at_ref(&remote, branch, &base, &[&base], "Keep B", &edits);
            let sync = || {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(
                    &marker,
                    &sync_options(),
                    |_| {},
                ))
            };
            let refused = sync().unwrap_err();
            let conflict = refused
                .downcast_ref::<FolderGitConflict>()
                .unwrap_or_else(|| panic!("{refused:#}"));
            assert_eq!(conflict.local_parent(), deletion);
            assert_eq!(conflict.incoming_parent(), incoming);
            let operands = serde_json::to_value(&conflict.tasks).unwrap();
            assert!(operands[0]["base"].as_str().unwrap().contains(&task.title));
            assert!(operands[0]["local"].is_null());
            assert!(
                operands[0]["incoming"]
                    .as_str()
                    .unwrap()
                    .contains(&peer.title)
            );
            assert!(refused.to_string().contains(&format!(
                "--resolve-conflict {} --no-push",
                conflict.conflict_id()
            )));
            assert_eq!(prior().as_ref(), Some(&base));
            assert_eq!(git_text(code, &["rev-parse", branch]), deletion);
            assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
            assert_eq!(exchange.a.title(task.id), task.title);
            let (_, head) = exchange
                .a
                .service
                .task_sync_folder_head(
                    &crate::work_service::task_sync_folder_counts::profile(),
                    Utc::now(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(head.import_basis().unwrap().commit, base);

            let file = conflict.conflict_worktree().join(".engram").join(&path);
            assert!(file.is_file());
            if delete {
                std::fs::remove_file(&file).unwrap();
            } else {
                std::fs::write(&file, crate::task_sync::pretty(&peer).unwrap()).unwrap();
            }
            let mut opts = sync_options();
            opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
            let resolve = || {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, &opts, |_| {}))
            };
            if initial.is_none() {
                AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
                    slot.set(Some(Box::new(|| bail!("interrupted adoption"))));
                });
                let crash = resolve().unwrap_err();
                assert!(
                    format!("{crash:#}").contains("interrupted adoption"),
                    "{crash:#}"
                );
                assert_eq!(exchange.a.title(task.id), task.title);
            }
            let receipt = resolve().unwrap();
            assert!(!receipt.pushed);
            assert_eq!(
                git_text(code, &["show", "-s", "--format=%P", &receipt.local_head]),
                format!("{deletion} {incoming}")
            );
            assert_eq!(git_text(code, &["rev-parse", branch]), deletion);
            assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
            if delete {
                assert_eq!(
                    git_text(
                        code,
                        &[
                            "ls-tree",
                            &receipt.local_head,
                            "--",
                            &format!(".engram/{path}")
                        ]
                    ),
                    ""
                );
            } else {
                assert_eq!(exchange.a.title(task.id), peer.title);
            }
            assert_eq!(sync().unwrap().local_head, receipt.local_head);
        }
    }

    #[test]
    fn sync_replans_pending_restoration_after_export_and_peer_advance() {
        use crate::work_service::task_sync_folder_counts::{document, profile};

        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let mut owner = exchange.tree.tasks[0].clone();
        let mut held = exchange.tree.tasks[1].clone();
        let other = &exchange.tree.tasks[2];
        let peer_only = document(3);
        let branch = "refs/heads/engram-data";
        let path = |id: WorkId| format!("tasks/{}.json", id.0);
        let file = |doc: &crate::task_sync::TaskDocument| {
            (path(doc.id), Some(crate::task_sync::pretty(doc).unwrap()))
        };
        let service = &exchange.a.service;
        let sync =
            || sync_runtime().block_on(service.sync_task_folder(&marker, &sync_options(), |_| {}));
        let head = || {
            service
                .task_sync_folder_head(&profile(), Utc::now())
                .unwrap()
                .unwrap()
                .1
        };

        let claims = exchange.a.claim_many(&[held.id, other.id], Utc::now());
        let deletion = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Remove held task",
            &[(path(held.id), None), (path(other.id), None)].into(),
        );
        let error = sync().unwrap_err();
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        for claim in &claims {
            exchange.a.release(claim, Utc::now());
            service
                .work_update_on(
                    Some(&owner.id.0.to_string()),
                    crate::work_service::WorkUpdateInput::AddPrerequisite {
                        prerequisite: claim.work_id.0.to_string(),
                        idempotency_key: format!("pending-{}", claim.work_id.0),
                    },
                    Utc::now(),
                )
                .unwrap();
        }

        // The peer alone supplies the restored task and its new prerequisite.
        // Its title edit on the owner overlaps the local graph change.
        owner.title = "Renamed by peer".into();
        held.title = "First restoration".into();
        held.prerequisites.push(peer_only.id);
        let restored = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &deletion,
            &[&deletion],
            "Restore with a new prerequisite",
            &[file(&owner), file(&held), file(&peer_only)].into(),
        );
        let error = format!("{:#}", sync().unwrap_err());
        assert!(
            error.contains(&other.id.0.to_string()) && error.contains("--rebuild"),
            "{error}"
        );
        assert_eq!(head().import_basis().unwrap().commit, deletion);
        let restored = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &restored,
            &[&restored],
            "Restore second prerequisite",
            &[file(other)].into(),
        );
        BEFORE_DIVERGENT_MERGE_ADMIT.with(|slot| {
            slot.set(Some(Box::new(|| bail!("stop before combined import"))));
        });
        let error = sync().unwrap_err();
        assert!(
            format!("{error:#}").contains("stop before combined import"),
            "{error:#}"
        );
        let exported = head();
        assert!(exported.pending.contains_key(&held.id));
        assert_eq!(exported.source.as_ref().unwrap().commit, deletion);
        assert_ne!(exported.import_basis().unwrap().commit, deletion);
        assert_eq!(exchange.a.title(held.id), exchange.tree.tasks[1].title);

        held.title = "Latest peer version".into();
        let latest = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &restored,
            &[&restored],
            "Advance just the restored task",
            &[file(&held)].into(),
        );
        let receipt = sync().unwrap();
        assert!(head().pending.is_empty());
        assert_eq!(exchange.a.title(held.id), held.title);
        assert_eq!(exchange.a.title(owner.id), owner.title);
        assert_eq!(exchange.a.title(peer_only.id), peer_only.title);
        let tasks = git::read_tasks_at(
            exchange.code(),
            &service.project_id,
            &receipt.local_head,
            [owner.id, held.id],
            crate::operation_time::MINIMUM,
        )
        .unwrap();
        let prerequisites = &tasks[&owner.id].as_ref().unwrap().prerequisites;
        assert!(prerequisites.contains(&held.id) && prerequisites.contains(&other.id));
        assert_eq!(
            tasks[&held.id].as_ref().unwrap().prerequisites,
            vec![peer_only.id]
        );
        assert_eq!(git_text(&remote, &["rev-parse", branch]), latest);
        assert_eq!(sync().unwrap().local_head, receipt.local_head);
    }

    #[test]
    fn sync_replays_a_restored_task_with_its_deferred_dependent() {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(2);
        let mut task = exchange.tree.tasks[0].clone();
        let id = task.id;
        let branch = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let path = format!("tasks/{}.json", id.0);
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let claim = exchange.a.claim(id, Utc::now());
        let removed = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Remove claimed task",
            &[(path.clone(), None)].into(),
        );
        let held = sync().unwrap_err();
        assert!(format!("{held:#}").contains("active_run"), "{held:#}");
        exchange.a.release(&claim, Utc::now());
        exchange.a.rename(&[id], "local");
        let title = exchange.a.title(id);
        let dependent = exchange.a.add("New dependent");
        exchange
            .a
            .service
            .work_update_on(
                Some(&dependent.0.to_string()),
                crate::work_service::WorkUpdateInput::AddPrerequisite {
                    prerequisite: id.0.to_string(),
                    idempotency_key: "depend-on-restoration".into(),
                },
                Utc::now(),
            )
            .unwrap();
        task.prerequisites.push(exchange.tree.tasks[1].id);
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &removed,
            &[&removed],
            "Restore with prerequisite",
            &[(path, Some(crate::task_sync::pretty(&task).unwrap()))].into(),
        );
        super::super::task_sync_conflict::AFTER_DIVERGENT_MERGE_CAS.with(|slot| {
            slot.set(Some(Box::new(|| bail!("stop after restoration"))));
        });
        let crash = sync().unwrap_err();
        assert!(
            format!("{crash:#}").contains("stop after restoration"),
            "{crash:#}"
        );
        let published = git_text(exchange.code(), &["rev-parse", private]);
        assert_eq!(read_task_doc(exchange.code(), &published, id).title, title);
        assert!(
            git::absent_task_ids(
                exchange.code(),
                &exchange.tree.project.project_id,
                &published,
                &[dependent],
            )
            .unwrap()
            .contains(&dependent)
        );

        let receipt = sync().unwrap();
        assert!(receipt.held_tasks.is_empty());
        let restored = read_task_doc(exchange.code(), &receipt.local_head, id);
        assert_eq!(restored.title, title);
        assert_eq!(restored.prerequisites, task.prerequisites);
        assert_eq!(
            read_task_doc(exchange.code(), &receipt.local_head, dependent).prerequisites,
            vec![id],
        );
        assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
        assert_eq!(sync().unwrap().local_head, receipt.local_head);
    }

    #[test]
    fn sync_reports_a_new_claim_before_selecting_a_released_merge() {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let mut task = exchange.tree.tasks[0].clone();
        let id = task.id;
        let claim = exchange.a.claim(id, Utc::now());
        task.prerequisites.push(exchange.tree.tasks[1].id);
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base,
            &[&base],
            "Add peer prerequisite",
            &[(
                format!("tasks/{}.json", id.0),
                Some(crate::task_sync::pretty(&task).unwrap()),
            )]
            .into(),
        );
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let held = sync().unwrap_err();
        assert!(format!("{held:#}").contains("active_run"), "{held:#}");
        exchange.a.release(&claim, Utc::now());
        exchange.a.rename(&[id], "local");
        let title = exchange.a.title(id);
        let claim_slot = claim_before_merge_admission(&exchange, id);
        let mut output = TaskComparisonOutput::new(exchange.code().join("private-hold"));
        let error = sync_runtime()
            .block_on(exchange.a.service.sync_task_folder_with_comparisons(
                &marker,
                &sync_options(),
                |_| {},
                Some(&mut output),
            ))
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::ActiveRun,
                    ..
                })
            ),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains(&id.0.to_string()),
            "{error:#}"
        );
        assert!(
            error.downcast_ref::<FolderGitConflict>().is_none(),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        assert_eq!(
            git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"]
            ),
            incoming
        );
        assert_eq!(exchange.a.title(id), title);
        let claim = claim_slot.lock().unwrap().take().unwrap();
        exchange.a.release(&claim, Utc::now());
        // The peer advances while the hold clears. Both changes since
        // the confirmed private tip affect titles only.
        let mut other = exchange.tree.tasks[1].clone();
        other.title = "Renamed prerequisite".into();
        let descendant = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &incoming,
            &[&incoming],
            "Rename peer prerequisite",
            &[(
                format!("tasks/{}.json", other.id.0),
                Some(crate::task_sync::pretty(&other).unwrap()),
            )]
            .into(),
        );
        crate::task_sync::folder_counts::start();
        let result = sync();
        let visits = crate::task_sync::folder_counts::finish();
        let receipt = result.unwrap();
        assert!(
            !visits.decoded.contains(&exchange.tree.tasks[2].id),
            "{visits:?}"
        );
        assert_eq!(exchange.a.title(other.id), other.title);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            descendant
        );
        assert!(receipt.held_tasks.is_empty());
        let merged = read_task_doc(exchange.code(), &receipt.local_head, id);
        assert_eq!(merged.title, title);
        assert_eq!(merged.prerequisites, task.prerequisites);
    }

    #[test]
    fn sync_replays_an_automatic_released_merge_after_ref_publication() {
        check_released_merge_replay(ReplayAdvance::Unchanged);
    }

    #[test]
    fn sync_reuses_the_admitted_released_merge_after_an_independent_peer_advance() {
        check_released_merge_replay(ReplayAdvance::Independent);
    }

    #[test]
    fn sync_replays_a_released_merge_with_an_unmerged_peer_title() {
        check_released_merge_replay(ReplayAdvance::Competing);
    }

    enum ReplayAdvance {
        Unchanged,
        Independent,
        Competing,
    }

    fn check_released_merge_replay(advance: ReplayAdvance) {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let mut peer = exchange.tree.tasks[0].clone();
        let id = peer.id;
        let claim = exchange.a.claim(id, Utc::now());
        peer.prerequisites.push(exchange.tree.tasks[1].id);
        let branch = "refs/heads/engram-data";
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Add peer prerequisite",
            &[(
                format!("tasks/{}.json", id.0),
                Some(crate::task_sync::pretty(&peer).unwrap()),
            )]
            .into(),
        );
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let error = sync().unwrap_err();
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        exchange.a.release(&claim, Utc::now());
        exchange.a.rename(&[id], "local");
        let title = exchange.a.title(id);

        super::super::task_sync_conflict::AFTER_DIVERGENT_MERGE_CAS.with(|slot| {
            slot.set(Some(Box::new(|| bail!("stop after automatic merge"))));
        });
        crate::task_sync::folder_counts::start();
        let crash = sync().unwrap_err();
        let visits = crate::task_sync::folder_counts::finish();
        // Only the title changed against the confirmed tip. The peer
        // prerequisite was already admitted when the claim was active.
        assert!(
            !visits.decoded.contains(&exchange.tree.tasks[2].id),
            "{visits:?}"
        );
        assert!(
            format!("{crash:#}").contains("stop after automatic merge"),
            "{crash:#}"
        );
        let published = git_text(
            exchange.code(),
            &["rev-parse", "refs/engram/data/engram-data"],
        );
        assert_ne!(published, incoming);
        let merged = read_task_doc(exchange.code(), &published, id);
        assert_eq!(merged.title, title);
        assert_eq!(merged.prerequisites, peer.prerequisites);
        let (recovered, expected, remote_tip) = if matches!(advance, ReplayAdvance::Competing) {
            let prior = peer.clone();
            peer.title = "Competing peer title".into();
            let advanced = commit_fixture_paths_at_ref(
                &remote,
                branch,
                &incoming,
                &[&incoming],
                "Compete after interrupted merge",
                &[(
                    format!("tasks/{}.json", id.0),
                    Some(crate::task_sync::pretty(&peer).unwrap()),
                )]
                .into(),
            );
            let mut error = sync().unwrap_err();
            let conflict = error
                .downcast_mut::<FolderGitConflict>()
                .expect("expected FolderGitConflict");
            assert_eq!(conflict.local_parent(), published);
            assert_eq!(conflict.incoming_parent(), advanced);
            let mut original = Vec::new();
            conflict.write_json(&mut original).unwrap();
            let inline_rows: Vec<serde_json::Value> = serde_json::from_slice(&original).unwrap();
            assert_eq!(
                inline_rows,
                vec![serde_json::json!({
                    "task": id.0.to_string(),
                    "operands_omitted": "metadata_only",
                    "held": {
                        "task": id.0.to_string(),
                        "operands_omitted": "metadata_only",
                    },
                })]
            );
            let inline_text = String::from_utf8_lossy(&original);
            assert!(
                !inline_text.contains(&peer.title)
                    && !inline_text.contains(&title)
                    && !inline_text.contains(&merged.title),
                "{inline_text}"
            );
            let cmp_dir = tempfile::tempdir().unwrap();
            let cmp_path = cmp_dir.path().join("released-merge-cmp");
            let mut cmp_out =
                crate::task_sync::folder_resolution::TaskComparisonOutput::new(cmp_path.clone());
            conflict.move_comparisons_to(&mut cmp_out);
            assert!(cmp_out.write().unwrap());
            let rows: Vec<serde_json::Value> = serde_json::from_slice(
                &std::fs::read(cmp_path.join("git_task_conflicts.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row["task"], id.0.to_string());
            let doc = |value: &serde_json::Value| {
                serde_json::from_str::<crate::task_sync::TaskDocument>(value.as_str().unwrap())
                    .unwrap()
            };
            assert_eq!(doc(&row["base"]), prior);
            assert_eq!(doc(&row["local"]), merged);
            assert_eq!(doc(&row["incoming"]), peer);
            assert_eq!(doc(&row["held"]["base"]), exchange.tree.tasks[0]);
            assert_eq!(doc(&row["held"]["local"]).title, title);
            assert_eq!(doc(&row["held"]["incoming"]), merged);
            let path = conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", id.0));
            let markers = std::fs::read_to_string(&path).unwrap();
            assert!(
                markers.contains("<<<<<<<")
                    && markers.contains(&peer.title)
                    && markers.contains(&title),
                "{markers}"
            );
            let mut choice = merged;
            choice.title = "Chosen title".into();
            let bytes = crate::task_sync::pretty(&choice).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let retry = sync().unwrap_err();
            let mut replay = Vec::new();
            retry
                .downcast_ref::<FolderGitConflict>()
                .unwrap()
                .write_json(&mut replay)
                .unwrap();
            assert_eq!(replay, original);
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            let mut options = sync_options();
            options.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
            let receipt = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &options, |_| {}),
                )
                .unwrap();
            (receipt, choice.title, advanced)
        } else {
            let mut independent = exchange.tree.tasks[1].clone();
            let tip = if matches!(advance, ReplayAdvance::Independent) {
                independent.title = "Renamed prerequisite".into();
                commit_fixture_paths_at_ref(
                    &remote,
                    branch,
                    &incoming,
                    &[&incoming],
                    "Rename prerequisite after interrupted merge",
                    &[(
                        format!("tasks/{}.json", independent.id.0),
                        Some(crate::task_sync::pretty(&independent).unwrap()),
                    )]
                    .into(),
                )
            } else {
                incoming
            };
            crate::task_sync::folder_counts::start();
            let result = sync();
            let visits = crate::task_sync::folder_counts::finish();
            let receipt = result.unwrap();
            // Only an independent advance needs a new preview.
            // Replaying the confirmed tip stays incremental.
            assert_eq!(
                visits
                    .decoded
                    .iter()
                    .filter(|id| **id == exchange.tree.tasks[2].id)
                    .count(),
                usize::from(matches!(advance, ReplayAdvance::Independent)),
                "{visits:?}"
            );
            assert_eq!(exchange.a.title(independent.id), independent.title);
            if matches!(advance, ReplayAdvance::Independent) {
                assert_eq!(
                    git_text(
                        exchange.code(),
                        &["show", "-s", "--format=%P", &receipt.local_head]
                    ),
                    format!("{published} {tip}")
                );
            }
            (receipt, title, tip)
        };
        assert!(recovered.held_tasks.is_empty());
        assert_eq!(exchange.a.title(id), expected);
        let final_doc = read_task_doc(exchange.code(), &recovered.local_head, id);
        assert_eq!(final_doc.title, expected);
        assert_eq!(final_doc.prerequisites, peer.prerequisites);
        assert_eq!(git_text(&remote, &["rev-parse", branch]), remote_tip);
        assert_eq!(sync().unwrap().local_head, recovered.local_head);
    }

    fn holder_service(
        host: &crate::work_service::task_sync_folder_counts::Host,
        claim: &crate::WorkClaim,
    ) -> LocalWorkService {
        LocalWorkService::new(
            host.database().to_owned(),
            host.service.project_id.clone(),
            "planner".into(),
            claim.holder.clone(),
            None,
        )
    }

    fn revise_held_title(
        host: &crate::work_service::task_sync_folder_counts::Host,
        claim: &crate::WorkClaim,
        title: &str,
    ) {
        holder_service(host, claim)
            .work_update_on(
                Some(&claim.work_id.0.to_string()),
                crate::work_service::WorkUpdateInput::Revise {
                    patch: crate::WorkRevisionPatch {
                        title: Some(title.into()),
                        ..Default::default()
                    },
                    idempotency_key: "holder-title".into(),
                },
                Utc::now(),
            )
            .unwrap();
    }

    #[test]
    fn sync_released_revert_needs_only_incremental_fast_forward_support() {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let original = &exchange.tree.tasks[0];
        let branch = "refs/heads/engram-data";
        let path = format!("tasks/{}.json", original.id.0);
        let edit = |parent: &str, task: &crate::task_sync::TaskDocument| {
            commit_fixture_paths_at_ref(
                &remote,
                branch,
                parent,
                &[parent],
                "Update peer title",
                &[(path.clone(), Some(crate::task_sync::pretty(task).unwrap()))].into(),
            )
        };
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let claim = exchange.a.claim(original.id, Utc::now());
        let mut peer = original.clone();
        peer.title = "Peer title".into();
        peer.priority = 0;
        let held = edit(&base, &peer);
        let error = sync().unwrap_err();
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        // The edit predates release, so perform it as the active holder.
        let local = "Holder title";
        revise_held_title(&exchange.a, &claim, local);
        assert_eq!(exchange.a.title(original.id), local);
        exchange.a.release(&claim, Utc::now());
        edit(&held, original);

        NEXT_SYNC_GIT_VERSION.set(Some(b"git version 2.42.9\n"));
        crate::task_sync::folder_counts::start();
        let result = sync();
        let visits = crate::task_sync::folder_counts::finish();
        let unused = NEXT_SYNC_GIT_VERSION.take();
        let receipt = result.unwrap();
        assert!(unused.is_some());
        assert!(
            !visits.decoded.contains(&exchange.tree.tasks[2].id),
            "{visits:?}"
        );
        assert_eq!(exchange.a.title(original.id), local);
        assert_eq!(
            read_task_doc(exchange.code(), &receipt.local_head, original.id).title,
            local
        );
    }

    #[test]
    fn sync_pending_removal_keeps_a_title_only_fast_forward_incremental() {
        let (exchange, marker, remote, base) = setup_sync_exchange_with_head(3);
        let tasks = &exchange.tree.tasks;
        let branch = "refs/heads/engram-data";
        let claim = exchange.a.claim(tasks[1].id, Utc::now());
        let deletion = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Remove the held task",
            &[(format!("tasks/{}.json", tasks[1].id.0), None)].into(),
        );
        let sync = || {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        };
        let private = || {
            git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            )
        };
        let error = sync().unwrap_err();
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        assert_eq!(private(), deletion);

        let mut edited = tasks[0].clone();
        edited.title = "New title".into();
        let successor = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &deletion,
            &[&deletion],
            "Edit a different title",
            &[(
                format!("tasks/{}.json", edited.id.0),
                Some(crate::task_sync::pretty(&edited).unwrap()),
            )]
            .into(),
        );
        crate::task_sync::folder_counts::start();
        let result = sync();
        let visits = crate::task_sync::folder_counts::finish();
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        assert_eq!(private(), successor);
        assert_eq!(exchange.a.title(edited.id), edited.title);
        assert_eq!(exchange.a.title(tasks[1].id), tasks[1].title);
        assert!(!visits.decoded.contains(&tasks[2].id), "{visits:?}");
        exchange.a.release(&claim, Utc::now());
    }

    #[test]
    fn sync_rechecks_interrupted_legacy_removals_before_sqlite_replay() {
        // Crash both at first ref creation and at established-ref adoption.
        // The memory profile also has to check the already fetched tree.
        enum Retry {
            Direct,
            Released,
            RetainPrerequisite,
            IndependentCheckout,
            InterruptedExport,
        }
        for ((exchange, marker, remote, base), retry) in [
            (setup_sync_exchange_with_head(2), Retry::Direct),
            (setup_migrated_sync_exchange(), Retry::Direct),
            (setup_memory_sync_exchange(), Retry::Direct),
            (setup_migrated_sync_exchange(), Retry::Released),
            (setup_migrated_sync_exchange(), Retry::RetainPrerequisite),
            (setup_migrated_sync_exchange(), Retry::IndependentCheckout),
            (setup_migrated_sync_exchange(), Retry::InterruptedExport),
        ] {
            let pending = !matches!(retry, Retry::Direct);
            let code = exchange.code();
            let task = &exchange.tree.tasks[1];
            let path = format!("tasks/{}.json", task.id.0);
            let mut changes = std::collections::BTreeMap::from([(path.clone(), None)]);
            let memory = directory::committed_folder_basis_in(code, &base)
                .unwrap()
                .unwrap()
                .memory_capable;
            let key = "interrupted-replay";
            let body = "Saved in the deletion commit only";
            if memory {
                let peer = exchange.new_peer();
                peer.service
                    .remember_project_memory(body.into(), Some(key.into()), false, None, Utc::now())
                    .unwrap();
                let exported = peer
                    .service
                    .export_project_memory_sync(&Default::default(), Utc::now())
                    .unwrap();
                let history = &exported.keys[key];
                let head = serde_json::json!({
                    "format": history.format,
                    "project_id": history.project_id,
                    "key": key,
                    "head": history.head,
                });
                changes.insert(
                    format!("memories/{key}/head.json"),
                    Some(serde_json::to_vec_pretty(&head).unwrap()),
                );
                for (id, revision) in &history.revisions {
                    changes.insert(
                        format!("memories/{key}/{id}.json"),
                        Some(serde_json::to_vec_pretty(revision).unwrap()),
                    );
                }
            }
            let check_memory = || {
                if memory {
                    let stored = exchange
                        .a
                        .service
                        .project_memory_full(
                            key,
                            None,
                            crate::argument_names::ArgumentNames::Cli,
                            Utc::now(),
                        )
                        .unwrap()
                        .memory;
                    assert_eq!(stored.body, body);
                    assert_eq!(stored.current_revision, 1);
                }
            };
            let deletion = commit_fixture_paths(
                code,
                &code.join(".git"),
                &base,
                &[&base],
                "Remove B before the crash",
                &changes,
            );
            git_push(
                code,
                &[
                    "push",
                    "origin",
                    &format!("{deletion}:refs/heads/engram-data"),
                ],
            );
            exchange.git(&["merge", "--ff-only", &deletion]);
            let sync = || {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(
                    &marker,
                    &sync_options(),
                    |_| {},
                ))
            };
            let interrupt_adoption = || {
                super::super::task_sync_conflict::AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT
                    .with(|slot| {
                        slot.set(Some(Box::new(|| bail!("interrupted after legacy CAS"))))
                    });
                let error = sync().unwrap_err();
                assert!(
                    format!("{error:#}").contains("interrupted after legacy CAS"),
                    "{error:#}"
                );
            };
            interrupt_adoption();
            let private = || git_text(code, &["rev-parse", "refs/engram/data/engram-data"]);
            assert_eq!(private(), deletion);
            assert_eq!(exchange.a.title(task.id), task.title);

            if pending {
                // Replay while the peer still has the deletion. A local
                // dependency prevents retirement, but records the Git tip.
                let owner = exchange.tree.tasks[0].id.0.to_string();
                let update = |change| {
                    exchange
                        .a
                        .service
                        .work_update_on(
                            Some(&owner),
                            change,
                            crate::work_service::task_sync_folder_counts::fixture_now(),
                        )
                        .unwrap()
                };
                update(crate::work_service::WorkUpdateInput::AddPrerequisite {
                    prerequisite: task.id.0.to_string(),
                    idempotency_key: "retain-prerequisite".into(),
                });
                let refused = sync().unwrap_err();
                assert!(
                    format!("{refused:#}").contains("retained_reference"),
                    "{refused:#}"
                );
                let (_, head) = exchange
                    .a
                    .service
                    .task_sync_folder_head(
                        &crate::work_service::task_sync_folder_counts::profile(),
                        Utc::now(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(head.import_basis().unwrap().commit, deletion);
                assert!(head.pending.contains_key(&task.id));
                assert_eq!(private(), deletion);
                if !matches!(retry, Retry::RetainPrerequisite) {
                    update(crate::work_service::WorkUpdateInput::RemovePrerequisite {
                        prerequisite: task.id.0.to_string(),
                        idempotency_key: "release-prerequisite".into(),
                    });
                }
            }

            let attached = crate::work_service::task_sync_folder_counts::document(3);
            let checkout = if matches!(retry, Retry::IndependentCheckout) {
                // A clean checkout adds a task while the remote restores B.
                // Neither descendant contains the other's independent work.
                std::fs::write(
                    exchange
                        .checkout
                        .join(format!(".engram/tasks/{}.json", attached.id.0)),
                    crate::task_sync::pretty(&attached).unwrap(),
                )
                .unwrap();
                exchange.commit("Independent attached task");
                git_text(&exchange.checkout, &["rev-parse", "HEAD"])
            } else if matches!(retry, Retry::InterruptedExport) {
                // The journal proves the edit to A, but B is still pending.
                // Crash again after adoption and restore B on the other branch.
                let profile = crate::work_service::task_sync_folder_counts::profile();
                exchange.a.rename(&exchange.ids()[..1], "manual");
                exchange
                    .a
                    .service
                    .export_task_sync_data_folder(
                        &exchange.data(),
                        &profile,
                        false,
                        None,
                        Utc::now(),
                    )
                    .unwrap();
                exchange.commit("Export A with B still pending");
                let export = git_text(&exchange.checkout, &["rev-parse", "HEAD"]);
                interrupt_adoption();
                assert_eq!(private(), export);
                assert_eq!(exchange.a.title(task.id), task.title);
                let owner = exchange.a.service.folder_write_owner().unwrap();
                assert!(
                    directory::FolderWrite::pending(&exchange.data(), Some(&owner))
                        .unwrap()
                        .is_some()
                );
                export
            } else {
                deletion.clone()
            };

            // A structural change as well as the restoration requires
            // full validation. Unrelated task A should be read only once.
            let sibling = crate::work_service::task_sync_folder_counts::document(2);
            let restored = commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/engram-data",
                &deletion,
                &[&deletion],
                "Restore B before retry",
                &[
                    (path, Some(crate::task_sync::pretty(task).unwrap())),
                    (
                        format!("tasks/{}.json", sibling.id.0),
                        Some(crate::task_sync::pretty(&sibling).unwrap()),
                    ),
                ]
                .into(),
            );
            // With a pending retry, A was edited locally and may be
            // re-exported. Count unrelated reads in the clean cases only.
            if !pending {
                crate::task_sync::folder_counts::start();
            }
            let receipt = sync().unwrap();
            if pending {
                assert!(
                    data_worktree::is_ancestor_sync(code, &restored, &receipt.local_head).unwrap()
                );
                let (_, head) = exchange
                    .a
                    .service
                    .task_sync_folder_head(
                        &crate::work_service::task_sync_folder_counts::profile(),
                        Utc::now(),
                    )
                    .unwrap()
                    .unwrap();
                assert!(!head.pending.contains_key(&task.id));
            } else {
                let visits = crate::task_sync::folder_counts::finish();
                assert_eq!(
                    visits
                        .decoded
                        .iter()
                        .filter(|id| **id == exchange.tree.tasks[0].id)
                        .count(),
                    1,
                    "{visits:?}"
                );
                assert_eq!(receipt.local_head, restored);
            }
            assert_eq!(exchange.a.title(sibling.id), sibling.title);
            assert!(!receipt.pushed);
            assert_eq!(private(), receipt.local_head);
            assert_eq!(exchange.a.title(task.id), task.title);
            assert_eq!(
                git_text(&exchange.checkout, &["rev-parse", "HEAD"]),
                checkout
            );
            if matches!(retry, Retry::RetainPrerequisite) {
                let owner = read_task_doc(code, &receipt.local_head, exchange.tree.tasks[0].id);
                assert_eq!(owner.prerequisites, vec![task.id]);
                assert_eq!(
                    read_task_doc(code, &receipt.local_head, task.id).id,
                    task.id
                );
            }
            if matches!(retry, Retry::IndependentCheckout) {
                assert!(
                    data_worktree::is_ancestor_sync(code, &checkout, &receipt.local_head).unwrap()
                );
                assert_eq!(exchange.a.title(attached.id), attached.title);
                assert_eq!(
                    read_task_doc(code, &receipt.local_head, task.id).id,
                    task.id
                );
                assert_eq!(
                    git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
                    restored
                );
            }
            if matches!(retry, Retry::InterruptedExport) {
                assert!(
                    data_worktree::is_ancestor_sync(code, &checkout, &receipt.local_head).unwrap()
                );
                let edited = exchange.tree.tasks[0].id;
                assert_eq!(exchange.a.title(edited), "task 0 manual");
                assert_eq!(
                    read_task_doc(code, &receipt.local_head, edited).title,
                    exchange.a.title(edited)
                );
                assert_eq!(
                    read_task_doc(code, &receipt.local_head, task.id).id,
                    task.id
                );
                let owner = exchange.a.service.folder_write_owner().unwrap();
                assert!(
                    directory::FolderWrite::pending(&exchange.data(), Some(&owner))
                        .unwrap()
                        .is_none()
                );
                assert_eq!(
                    git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
                    restored
                );
            }
            check_memory();
            assert_eq!(sync().unwrap().local_head, receipt.local_head);
            check_memory();
        }
    }

    #[test]
    fn sync_legacy_descendant_adoption_refuses_before_cas_when_sqlite_cannot_import() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Local claims ids[1] (active run) and syncs so both `sync_ref` and
        // `refs/heads/engram-data` are at `base_tip`.
        let claim = exchange.a.claim(ids[1], Utc::now());
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;
        run(&code, &["update-ref", "refs/heads/engram-data", &base_tip]);
        run(&exchange.checkout, &["reset", "--hard", &base_tip]);

        // Advance `refs/heads/engram-data` cleanly to a descendant modifying
        // locally claimed `ids[1]`.
        let mut legacy_task1 = read_task_doc(&code, &base_tip, ids[1]);
        legacy_task1.title = "Legacy edit on claimed task1".into();
        legacy_task1.priority = 0;
        let mut legacy_paths = std::collections::BTreeMap::new();
        legacy_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&legacy_task1).unwrap()),
        );
        let legacy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &legacy_paths,
            ))
            .unwrap();
        let legacy_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &legacy_tree,
                &[&base_tip],
                "Legacy manual commit editing claimed task1",
            ))
            .unwrap();
        run(
            &code,
            &["update-ref", "refs/heads/engram-data", &legacy_tip],
        );
        run(&exchange.checkout, &["reset", "--hard", &legacy_tip]);

        // Adoption must run SQLite dry-run BEFORE advancing `sync_ref`.
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("active_run"),
            "expected pre-CAS active_run refusal on legacy adoption, got: {err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            base_tip
        );

        // Once the local claim is released, legacy adoption succeeds cleanly.
        exchange.a.release(&claim, Utc::now());
        let adopted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(adopted.local_head, legacy_tip);
    }

    #[test]
    fn admit_tree_structure_and_bounds_rejects_deeply_nested_empty_subtrees() {
        let _no_wall_clock_deadlines =
            crate::task_sync::exchange::test_support::DisableWallClockDeadlines::enter();
        let (exchange, _, _) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();

        // Build an empty tree chain 9 levels deep under `.engram/evidence/`
        // (no leaf blobs at all) so only a directory-aware bounded walk sees it.
        let mut child = String::from_utf8(
            git::query(
                &code,
                &["mktree"],
                false,
                Some(b""),
                crate::operation_time::MINIMUM,
            )
            .unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();
        for level in (1..=8).rev() {
            let entry = format!("040000 tree {child}\td{level}\n");
            child = String::from_utf8(
                git::query(
                    &code,
                    &["mktree"],
                    false,
                    Some(entry.as_bytes()),
                    crate::operation_time::MINIMUM,
                )
                .unwrap(),
            )
            .unwrap()
            .trim()
            .to_owned();
        }
        let engram_tree = String::from_utf8(
            git::query(
                &code,
                &["mktree"],
                false,
                Some(format!("040000 tree {child}\tevidence\n").as_bytes()),
                crate::operation_time::MINIMUM,
            )
            .unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();
        let root_tree = String::from_utf8(
            git::query(
                &code,
                &["mktree"],
                false,
                Some(format!("040000 tree {engram_tree}\t.engram\n").as_bytes()),
                crate::operation_time::MINIMUM,
            )
            .unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();

        let err = admit_tree_structure_and_bounds_in(&code, &root_tree, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("maximum directory nesting depth"),
            "expected empty deeply nested subtree rejection, got: {err:#}"
        );
    }

    #[test]
    fn sync_conflict_post_cas_crash_recovery_preserves_state_on_new_active_run_hold() {
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Peer edits both ids[0] (conflict with local) and ids[1].
        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer updated task1".into();
        peer_task1.priority = 0;
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[&base_tip],
                "Peer edits task0 and task1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Local edits ids[0] -> isolated conflict on ids[0].
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

        // Resolve ids[0] cleanly and simulate a crash AFTER CAS and BEFORE
        // SQLite commits the import.
        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| bail!("simulated crash after CAS"))));
        });
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated crash after CAS"));
        let published_oid = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // Before retrying, local acquires an active claim on ids[1] (which the
        // published merge modifies). Recovery MUST roll back SQLite and KEEP
        // the conflict record intact rather than deleting it after a partial
        // import.
        let claim = exchange.a.claim(ids[1], Utc::now());
        let hold_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{hold_err:#}").contains("active_run"),
            "expected active_run refusal on post-CAS recovery, got: {hold_err:#}"
        );
        assert!(
            load_conflict_state(
                &code,
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data",
            )
            .unwrap()
            .is_some(),
            "partial recovery import must NOT delete conflict state"
        );
        let recorded_basis = exchange
            .a
            .service
            .task_sync_folder_head(
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                Utc::now(),
            )
            .unwrap()
            .and_then(|(_, head)| head.import_basis().map(|basis| basis.commit));
        assert_ne!(
            recorded_basis.as_deref(),
            Some(published_oid.as_str()),
            "partial recovery import must roll back SQLite basis"
        );

        // Once the claim is released, retrying `--resolve-conflict` finishes
        // importing cleanly and removes the conflict state.
        exchange.a.release(&claim, Utc::now());
        let resumed = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(resumed.local_head, published_oid);
        assert_eq!(exchange.a.title(ids[1]), "Peer updated task1");
        assert!(
            load_conflict_state(
                &code,
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data",
            )
            .unwrap()
            .is_none(),
            "conflict state must be cleaned up after full recovery import"
        );
    }

    #[test]
    fn sync_export_intent_over_2mib_round_trips_and_recovers_under_real_durability() {
        let (exchange, marker, _, initial_head) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let lookup = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        let (_, head) = exchange
            .a
            .service
            .task_sync_folder_head(&lookup, Utc::now())
            .unwrap()
            .unwrap();

        // 1. Verify a realistic `MAX_TASKS` (100,000-entry) export intent with
        // populated `FolderDisk::Written.files`, `exported`, and `changed_ids`
        // (> 20 MiB compact JSON) round-trips cleanly under real OS durability
        // (`FlushFileBuffers` on Windows / `fsync` on Unix).
        let bulk_count = crate::task_sync::directory::MAX_TASKS;
        let sample_fp = "a".repeat(64);
        let mut many_ids = Vec::with_capacity(bulk_count);
        let mut written_files = std::collections::BTreeMap::new();
        let mut exported_map = std::collections::BTreeMap::new();
        for _ in 0..bulk_count {
            let id = WorkId(uuid::Uuid::new_v4());
            many_ids.push(id);
            written_files.insert(id, Some(sample_fp.clone()));
            exported_map.insert(id, Some(sample_fp.clone()));
        }
        let mut bulk_head = head;
        let from_source = bulk_head.source.clone().expect("enrolled head has source");
        bulk_head.disk = crate::storage::FolderDisk::Written {
            from: from_source,
            files: written_files,
        };
        bulk_head.exported = exported_map;
        let large_intent = SyncExportIntent {
            schema_version: 1,
            owner: exchange.a.service.folder_write_owner().unwrap(),
            project_id: exchange.tree.project.project_id.clone(),
            branch: "engram-data".to_owned(),
            sync_ref: sync_ref_name("engram-data"),
            parent_oid: initial_head.clone(),
            planned_commit_oid: initial_head.clone(),
            next_head: bulk_head,
            task_bytes: 0,
            changed_ids: many_ids,
            include_memories: false,
            confirming_holds: BTreeSet::new(),
        };
        let serialized_len = serde_json::to_vec(&large_intent).unwrap().len();
        assert!(
            serialized_len > 20 * 1024 * 1024,
            "expected realistic MAX_TASKS intent > 20 MiB, got {serialized_len} bytes"
        );
        crate::durability::with_real_durability(|| {
            save_export_intent_atomic(&common_dir, &large_intent).unwrap();
            let loaded = load_export_intent(
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data",
            )
            .unwrap()
            .expect("MAX_TASKS-scale export intent must load cleanly");
            assert_eq!(loaded.changed_ids.len(), bulk_count);
            assert_eq!(loaded.next_head.exported.len(), bulk_count);
            remove_export_intent(
                &common_dir,
                &exchange.tree.project.project_id,
                "engram-data",
            )
            .unwrap();
        });

        // 2. Verify a real post-CAS export crash under real OS durability
        // persists a compact intent (reconstructing task docs from the pinned
        // Git commit on recovery).
        exchange.a.rename(&ids[..1], "Durable post-CAS export");
        AFTER_EXPORT_CAS_BEFORE_CONFIRM.with(|slot| {
            slot.set(Some(Box::new(|| bail!("simulated export crash after CAS"))));
        });
        let crash = crate::durability::with_real_durability(|| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        })
        .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated export crash after CAS"));
        let recovered = crate::durability::with_real_durability(|| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &sync_options(),
                |_| {},
            ))
        })
        .unwrap();
        assert_ne!(recovered.local_head, initial_head);
        assert_eq!(
            read_task_doc(&code, &recovered.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );
    }

    #[test]
    fn sync_conflict_resolve_refuses_local_unpublished_hold_before_cas() {
        let (exchange, marker, remote, _) = setup_sync_exchange_with_head(3);
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // 1. Local claims ids[1] and publishes the initial state.
        let claim = exchange.a.claim(ids[1], Utc::now());
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

        // 2. Peer updates ids[1] to depend on ids[2] (without touching ids[2]);
        // local fast-forwards and records ids[1] as `Held (active_run)` in `head.pending`.
        let mut peer_task1 = exchange.tree.tasks[1].clone();
        peer_task1.title = "Peer held task1".into();
        peer_task1.prerequisites = vec![ids[2]];
        let mut hold_paths = std::collections::BTreeMap::new();
        hold_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let peer_hold_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "peer updates task1 to depend on task2",
            &hold_paths,
        );
        let hold_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{hold_err:#}").contains("active_run"),
            "expected fast-forward active_run hold, got: {hold_err:#}"
        );

        // 3. Peer edits ids[0] on top of `peer_hold_tip`; local edits ids[0]
        // (while ids[1] remains held) and syncs to open an isolated conflict.
        let mut peer_task0 = exchange.tree.tasks[0].clone();
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let _peer_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &peer_hold_tip,
            &[peer_hold_tip.as_str()],
            "peer edit task0",
            &peer_paths,
        );

        exchange.a.rename(&ids[..1], "Local conflicting task0");
        exchange
            .a
            .rename(&ids[2..3], "Local sibling before conflict");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

        // 4. Resolve ids[0] cleanly, release the claim on ids[1] (removing
        // `active_run`), and make an unpublished local planning edit on ids[2]
        // so retrying held ids[1] yields `Held (local_planning_unpublished)`.
        let mut resolved_task0 = exchange.tree.tasks[0].clone();
        resolved_task0.title = "Resolved task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        exchange.a.release(&claim, Utc::now());
        exchange.a.rename(&ids[2..3], "Local unpublished task2");

        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        let mut resolve_opts = sync_options();
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let resolve_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{resolve_err:#}").contains("local_planning_unpublished")
                && format!("{resolve_err:#}").contains("--abort-conflict"),
            "expected pre-CAS refusal naming local_planning_unpublished and recovery guidance, got: {resolve_err:#}"
        );
        // `sync_ref` must remain untouched and conflict must stay Open.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before
        );
        let state = load_conflict_state(
            &code,
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .expect("conflict must remain open after pre-CAS refusal");
        assert_eq!(state.phase, ConflictPhase::Open);

        // Recovery route: abort with --keep-files so local edits can export before re-merging.
        let mut abort_opts = sync_options();
        abort_opts.conflict_action = SyncConflictAction::Abort {
            id: conflict.conflict_id(),
            mode: AbortConflictMode::KeepFiles,
        };
        let aborted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &abort_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(aborted.local_head, local_before);
        assert!(conflict.conflict_worktree().exists());

        // Follow-up plain sync exports the unpublished local edit on ids[2]
        // and clears the held ids[1] before re-opening the conflict on ids[0].
        let follow_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let reopened = follow_err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| {
                panic!("expected reopened conflict after export, got: {follow_err:#}")
            });
        let tip_after_export = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        assert_ne!(tip_after_export, local_before);
        assert_eq!(
            read_task_doc(&code, &tip_after_export, ids[2]).title,
            exchange.a.title(ids[2])
        );
        assert_ne!(reopened.conflict_id(), conflict.conflict_id());
        let reopened_state = load_conflict_state(
            &code,
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .expect("reopened conflict state must be recorded");
        assert!(
            reopened_state
                .conflicted_paths
                .iter()
                .any(|p| p.ends_with(&format!("{}.json", ids[0].0))),
            "expected reopened conflict to name ids[0], got {:?}",
            reopened_state.conflicted_paths
        );
    }

    #[test]
    fn sync_export_intent_recovers_before_legacy_descendant_adoption() {
        let (exchange, marker, _, initial_head) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // 1. Crash right after ref-only export CAS `update-ref` before SQLite
        // confirmation, leaving `sync_ref` at export commit E and an export intent.
        exchange.a.rename(&ids[..1], "Exported before crash");
        AFTER_EXPORT_CAS_BEFORE_CONFIRM.with(|slot| {
            slot.set(Some(Box::new(|| bail!("simulated export crash after CAS"))));
        });
        let crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated export crash after CAS"));
        let exported_tip = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        assert_ne!(exported_tip, initial_head);

        // 2. Make a subsequent local edit on ids[0] AND create a clean manual
        // descendant L of E on `refs/heads/engram-data` (editing ids[1]).
        exchange.a.rename(&ids[..1], "Post-crash local edit");
        let mut legacy_task1 = read_task_doc(&code, &exported_tip, ids[1]);
        legacy_task1.title = "Manual legacy descendant edit on task1".into();
        let mut legacy_paths = std::collections::BTreeMap::new();
        legacy_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&legacy_task1).unwrap()),
        );
        let legacy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&exported_tip),
                &legacy_paths,
            ))
            .unwrap();
        let legacy_descendant = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &legacy_tree,
                &[exported_tip.as_str()],
                "manual descendant on legacy branch",
            ))
            .unwrap();
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_descendant.as_str()],
        );

        // 3. Sync must recover the export intent against E BEFORE dry-running
        // legacy adoption of L, so L is adopted cleanly and the post-crash edit
        // on ids[0] exports cleanly without a false peer-overlap refusal.
        let recovered = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(
            read_task_doc(&code, &recovered.local_head, ids[1]).title,
            "Manual legacy descendant edit on task1"
        );
        assert_eq!(
            read_task_doc(&code, &recovered.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_retry_preserves_repeated_spaces_in_error_command() {
        let selectors = SyncCliInvocation {
            home: Some("local  home".into()),
            ..Default::default()
        };
        let command = super::super::task_sync_conflict::format_resolve_conflict_command(
            &sync_invocation(&selectors, false),
            "cid-1",
            "origin",
            "engram-data",
            true,
            false,
            None,
        );
        let rendered = crate::terminal_error_line(&command);
        let probe = rendered.replacen("engram", r#"printf "%s\000""#, 1);
        let output = std::process::Command::new("sh")
            .args(["-c", &probe])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stdout,
            b"--home=local  home\0sync\0--resolve-conflict\0cid-1\0--no-push\0"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_recovery_round_trips_trailing_newlines_and_non_utf8_selectors() {
        use std::os::unix::ffi::OsStringExt;
        let selectors = SyncCliInvocation {
            home: Some("local home\n\n".into()),
            project_file: Some(std::ffi::OsString::from_vec(b"project\xff\n".to_vec()).into()),
            ..Default::default()
        };
        let invocation = sync_invocation(&selectors, true);
        let command = super::super::task_sync_conflict::format_resolve_conflict_command(
            &invocation,
            "cid-1",
            "local remote\n\n",
            "engram-data",
            true,
            false,
            None,
        );
        // Substitute a byte-reporting command for the CLI in this fixture.
        let probe = command.replacen("exec engram", r#"printf "%s\000""#, 1);
        let output = std::process::Command::new("sh")
            .args(["-c", &probe])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"--home=local home\n\n\0--project-file=project\xff\n\0sync\0--json\0--resolve-conflict\0cid-1\0--remote=local remote\n\n\0--no-push\0");
    }

    #[test]
    fn sync_conflict_resolve_validates_remote_before_publishing() {
        let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let branch = "refs/heads/engram-data";
        let peer_tip = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base_tip,
            &[&base_tip],
            "peer conflict",
            &peer_paths,
        );
        let sync = |options: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, options, |_| {}),
            )
        };
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let ordinary = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let err = sync(&ordinary).unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0".into();
        let edit = conflict
            .conflict_worktree()
            .join(format!(".engram/tasks/{}.json", ids[0].0));
        let choice = crate::task_sync::pretty(&resolved_task0).unwrap();
        std::fs::write(&edit, &choice).unwrap();

        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        let action = SyncConflictAction::Resolve(conflict.conflict_id());
        let bad_err = sync(&FolderSyncOptions {
            remote: "nonexistent-remote",
            conflict_action: action,
            ..ordinary
        })
        .unwrap_err();
        assert!(
            format!("{bad_err:#}").contains("read the configured data remote"),
            "expected remote validation error, got: {bad_err:#}"
        );
        // `sync_ref` and conflict state must remain untouched after invalid options!
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before
        );
        let state = load_conflict_state(
            &code,
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        )
        .unwrap()
        .expect("conflict must remain open after remote validation failure");
        assert_eq!(state.phase, ConflictPhase::Open);

        let strict = FolderSyncOptions {
            conflict_action: action,
            ..strict_options()
        };
        let replica = code.parent().unwrap().join("replica.git");
        copy_dir_recursive(&remote, &replica);
        let point_to = |path: &Path| {
            run(
                &code,
                &["remote", "set-url", "origin", &git_config_path(path)],
            );
        };
        let refuse = |reason: &str| {
            let error = sync(&strict).unwrap_err();
            let detail = format!("{error:#}");
            assert!(detail.contains(reason), "{detail}");
            assert_eq!(
                error
                    .downcast_ref::<PublicationStatus>()
                    .unwrap()
                    .push_attempts,
                0
            );
            assert!(
                ImportJournal::publication(&common_dir, &state.project_id, &state.branch)
                    .read_record::<serde_json::Value>()
                    .unwrap()
                    .is_none()
            );
            assert_eq!(std::fs::read(&edit).unwrap(), choice);
            assert_eq!(
                git_text(&code, &["rev-parse", &state.sync_ref]),
                local_before
            );
            for repo in [&remote, &replica] {
                assert_eq!(git_text(repo, &["rev-parse", branch]), peer_tip);
            }
            detail
        };

        // Same remote name, same incoming commit, different destination.
        point_to(&replica);
        refuse("sync conflict destination changed");
        point_to(&remote);

        // Pre-upgrade conflicts lack the proof. An address observed now
        // must never substitute for the one at opening.
        let mut older = state.clone();
        older.opening.target = None;
        let save = |record| {
            super::super::task_sync_conflict::save_conflict_state_atomic(&common_dir, record)
                .unwrap();
        };
        save(&older);
        let guidance = refuse("no verified destination");
        assert!(guidance.contains(&state.abort_command(false)), "{guidance}");
        save(&state);

        let resolved = sync(&strict).unwrap();
        assert!(resolved.pushed);
        assert_eq!(resolved.publication_status.unwrap().push_attempts, 1);
        assert_ne!(resolved.local_head, local_before);
        assert_eq!(
            git_text(&remote, &["rev-parse", branch]),
            resolved.local_head
        );
        assert_eq!(git_text(&replica, &["rev-parse", branch]), peer_tip);
    }

    #[test]
    fn sync_conflict_recovery_after_sqlite_commit_before_cleanup_task_only() {
        for retry_with_resolve in [false, true] {
            let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
            let code = exchange.code().to_path_buf();
            let common_dir = code.join(".git");
            let ids = exchange.ids();

            let mut peer_task0 = exchange.tree.tasks[0].clone();
            peer_task0.title = "Peer conflicting task0".into();
            peer_task0.priority = 0;
            let mut peer_paths = std::collections::BTreeMap::new();
            peer_paths.insert(
                format!("tasks/{}.json", ids[0].0),
                Some(crate::task_sync::pretty(&peer_task0).unwrap()),
            );
            let _peer_tip = commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/engram-data",
                &base_tip,
                &[base_tip.as_str()],
                "peer conflict",
                &peer_paths,
            );

            exchange.a.rename(&ids[..1], "Local conflicting task0");
            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap_err();
            let conflict = err
                .downcast_ref::<FolderGitConflict>()
                .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

            let mut resolved_task0 = exchange.tree.tasks[0].clone();
            resolved_task0.title = "Resolved task0".into();
            std::fs::write(
                conflict
                    .conflict_worktree()
                    .join(format!(".engram/tasks/{}.json", ids[0].0)),
                crate::task_sync::pretty(&resolved_task0).unwrap(),
            )
            .unwrap();

            // Crash AFTER SQLite commits the resolved merge commit and BEFORE
            // `remove_conflict_state` removes the conflict record (task-only folder).
            crate::work_service::task_sync_conflict::AFTER_CONFLICT_IMPORT_BEFORE_CLEANUP.with(
                |slot| {
                    slot.set(Some(Box::new(|| {
                        bail!("simulated crash after SQLite commit before cleanup")
                    })));
                },
            );
            let mut resolve_opts = sync_options();
            resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
            let crash = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &resolve_opts, |_| {}),
                )
                .unwrap_err();
            assert!(
                format!("{crash:#}").contains("simulated crash after SQLite commit before cleanup")
            );
            let published_tip = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
            assert_eq!(exchange.a.title(ids[0]), "Resolved task0");
            assert!(
                load_conflict_state(
                    &code,
                    &common_dir,
                    &exchange.tree.project.project_id,
                    "engram-data",
                )
                .unwrap()
                .is_some()
            );

            let mut abort = sync_options();
            abort.conflict_action = SyncConflictAction::Abort {
                id: conflict.conflict_id(),
                mode: AbortConflictMode::KeepFiles,
            };
            let refusal = sync_runtime()
                .block_on(exchange.a.service.sync_task_folder(&marker, &abort, |_| {}))
                .unwrap_err();
            assert!(
                format!("{refusal:#}").contains("already published"),
                "{refusal:#}"
            );
            assert_eq!(
                git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
                published_tip
            );

            // Both plain sync AND `--resolve-conflict` must recover cleanly
            // without wedging on `same_tip` with a `before_commit` hook.
            let retry_opts = if retry_with_resolve {
                resolve_opts
            } else {
                sync_options()
            };
            // The original publication committed. Even a mode refusal
            // must report it. Simulate a pre-receipt record on plain retry.
            if !retry_with_resolve {
                let mut state = load_conflict_state(
                    &code,
                    &common_dir,
                    &exchange.tree.project.project_id,
                    "engram-data",
                )
                .unwrap()
                .unwrap();
                // The old writer also had no exchange-wide import journal.
                ImportJournal::new(
                    &common_dir,
                    &exchange.tree.project.project_id,
                    "engram-data",
                    &exchange.a.service.folder_write_owner().unwrap(),
                )
                .clear()
                .unwrap();
                state.planned_import = None;
                super::super::task_sync_conflict::save_conflict_state_atomic(&common_dir, &state)
                    .unwrap();
            }
            let mut wrong_mode = sync_options();
            wrong_mode.no_push = false;
            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &wrong_mode, |_| {}),
                )
                .unwrap_err();
            let report = format!("{err:#}");
            assert!(report.contains("--no-push"), "{report}");
            if retry_with_resolve {
                assert!(
                    report.contains(&format!("SQLite recorded data commit {published_tip}"))
                        && report.contains(&format!("task {}", ids[0].0)),
                    "{report}"
                );
            } else {
                assert!(
                    report.contains(&format!(
                        "SQLite basis {published_tip} includes resolution {published_tip}"
                    )) && !report.contains(&format!("task {}", ids[0].0)),
                    "{report}"
                );
            }
            // The mixed resolution committed before the interruption. A
            // later ordinary import must evaluate its own title change.
            let expected = if retry_with_resolve {
                let claim = exchange.a.claim(ids[0], Utc::now());
                let mut next = resolved_task0.clone();
                next.title = "Title received during conflict cleanup".into();
                let successor = commit_fixture_paths(
                    &code,
                    &common_dir,
                    &published_tip,
                    &[&published_tip],
                    "Rename after the resolved commit",
                    &[(
                        format!("tasks/{}.json", ids[0].0),
                        Some(crate::task_sync::pretty(&next).unwrap()),
                    )]
                    .into(),
                );
                git_push(
                    &code,
                    &[
                        "push",
                        "origin",
                        &format!("{successor}:refs/heads/engram-data"),
                    ],
                );
                Some((next.title, successor, claim))
            } else {
                None
            };
            let recovered = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &retry_opts, |_| {}),
                )
                .unwrap();
            if let Some((title, successor, claim)) = expected {
                assert_eq!(recovered.local_head, successor);
                assert_eq!(exchange.a.title(ids[0]), title);
                let store = crate::SqliteStore::open(exchange.a.database()).unwrap();
                let item = store.get_work_item(ids[0]).unwrap();
                assert_eq!(
                    store.current_work_claim(ids[0]).unwrap(),
                    Some(crate::domain::WorkClaim {
                        accepted_work_revision: item.revision,
                        revision: claim.revision + 1,
                        ..claim
                    })
                );
            } else {
                assert_eq!(recovered.local_head, published_tip);
            }
            assert!(
                load_conflict_state(
                    &code,
                    &common_dir,
                    &exchange.tree.project.project_id,
                    "engram-data",
                )
                .unwrap()
                .is_none(),
                "conflict state must be cleaned up on recovery (retry_with_resolve={retry_with_resolve})"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sync_conflict_binds_remote_and_no_push_and_prints_recovery_flags() {
        let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Add a second remote `upstream` pointing to a separate bare repo.
        let upstream = code.parent().unwrap().join("upstream.git");
        copy_dir_recursive(&remote, &upstream);
        add_remote_config(&code, "upstream", &upstream);

        let mut peer_task0 = exchange.tree.tasks[0].clone();
        peer_task0.title = "Upstream peer conflict task0".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let _peer_tip = commit_fixture_paths_at_ref(
            &upstream,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "upstream peer conflict",
            &peer_paths,
        );

        // Open conflict with `--remote upstream --no-push`.
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let mut open_opts = sync_options();
        open_opts.remote = "upstream";
        open_opts.no_push = true;
        open_opts.include_memories = true;
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &open_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));
        let msg = conflict.to_string();
        assert!(
            msg.contains("--remote=upstream") && msg.contains("--no-push"),
            "printed recovery command must preserve --remote and --no-push, got: {msg}"
        );

        let mut resolved_task0 = exchange.tree.tasks[0].clone();
        resolved_task0.title = "Resolved upstream task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // A refused switch from ordinary to strict sync must not bind
        // the wrong destination or profile to all future retries.
        let obligation = ImportJournal::publication(
            &common_dir,
            &exchange.tree.project.project_id,
            "engram-data",
        );
        let unbound = || {
            assert!(
                obligation
                    .read_record::<serde_json::Value>()
                    .unwrap()
                    .is_none()
            );
        };
        let resume = FolderSyncOptions {
            remote: "upstream",
            no_push: true,
            include_memories: true,
            conflict_action: SyncConflictAction::Resolve(conflict.conflict_id()),
            ..strict_options()
        };
        let refuse = |options: &FolderSyncOptions<'_>, expected: &str| {
            let error = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, options, |_| {}),
                )
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<PublicationStatus>()
                    .unwrap()
                    .push_attempts,
                0
            );
            assert_eq!(
                git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
                local_before
            );
            unbound();
            let text = format!("{error:#}");
            assert!(text.contains(expected), "{text}");
            text
        };
        refuse(
            &FolderSyncOptions {
                remote: "origin",
                ..resume
            },
            "bound to remote upstream",
        );
        refuse(
            &FolderSyncOptions {
                no_push: false,
                ..resume
            },
            "--no-push",
        );
        refuse(
            &FolderSyncOptions {
                conflict_action: SyncConflictAction::Resolve("wrong-id"),
                ..resume
            },
            "open conflict id",
        );
        let missing_profile = refuse(
            &FolderSyncOptions {
                include_memories: false,
                ..resume
            },
            "--include-memories",
        );
        assert!(
            missing_profile.contains("--require-full-apply"),
            "{missing_profile}"
        );

        // A different address must not bind. Even at the original
        // address, a copy of the old history must fail independently.
        let repoint = |path: &Path| {
            run(
                &code,
                &["remote", "set-url", "upstream", &git_config_path(path)],
            );
        };
        repoint(&remote);
        refuse(&resume, "sync conflict destination changed");
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            base_tip
        );
        repoint(&upstream);
        let saved = upstream.with_extension("original");
        std::fs::rename(&upstream, &saved).unwrap();
        copy_dir_recursive(&remote, &upstream);
        refuse(&resume, "sync branch history changed");
        std::fs::rename(&upstream, upstream.with_extension("old")).unwrap();
        std::fs::rename(&saved, &upstream).unwrap();

        // 2.5. If an unpublished legacy commit appears on `refs/heads/engram-data`
        // while the conflict is open, `--resolve-conflict` must refuse before CAS
        // rather than publishing a merge that omits the legacy work.
        let mut legacy_extra_task1 = exchange.tree.tasks[1].clone();
        legacy_extra_task1.title = "Unpublished legacy edit during conflict".into();
        let mut legacy_extra_paths = std::collections::BTreeMap::new();
        legacy_extra_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&legacy_extra_task1).unwrap()),
        );
        let legacy_extra_tip = commit_fixture_paths(
            &code,
            &common_dir,
            &local_before,
            &[local_before.as_str()],
            "unpublished legacy commit while conflict open",
            &legacy_extra_paths,
        );
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_extra_tip.as_str()],
        );
        let exact_opts = FolderSyncOptions {
            require_full_apply: false,
            ..resume
        };
        let legacy_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &exact_opts, |_| {}),
            )
            .unwrap_err();
        let legacy_err_text = format!("{legacy_err:#}");
        assert!(
            legacy_err_text.contains("refs/heads/engram-data")
                && legacy_err_text.contains("--abort-conflict"),
            "expected pre-CAS legacy branch refusal with reconciliation guidance, got: {legacy_err_text}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before
        );
        // Reconcile legacy branch back to `local_before` so resolution can proceed.
        run(
            &exchange.checkout,
            &["reset", "--hard", local_before.as_str()],
        );

        unbound();
        // 3. Resolving with matching `--remote upstream --no-push` succeeds without pushing.
        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resume, |_| {}),
            )
            .unwrap();
        assert!(!receipt.pushed);
        assert_eq!(
            receipt.publication_status.unwrap().publication,
            SyncPublication::NoPush
        );
        assert_ne!(receipt.local_head, local_before);

        // 4. Verify shell quoting of metacharacters (`$`, ASCII and typographic
        // apostrophes, leading `@` splatting, leading/embedded U+200D ZWJ,
        // U+00A0 NBSP, and consecutive spaces) survives CLI refusal rendering
        // (`terminal_error_line`) and round-trips cleanly through the host
        // shell to a native executable (`git rev-parse --sq-quote`), plus
        // custom branch formatting and post-CAS/offline-fetch persistence of
        // `--no-push`.
        let shell_cases = [
            ("topic$team", " 'topic$team'"),
            ("team's$data", " 'team'\\''s$data'"),
            ("team\u{2019}s$data", " 'team\u{2019}s$data'"),
            ("@team", " '@team'"),
            (
                "topic\u{1F469}\u{200D}\u{1F4BB}",
                " 'topic\u{1F469}\u{200D}\u{1F4BB}'",
            ),
            ("\u{200D}\u{200D}lead", " '\u{200D}\u{200D}lead'"),
            ("team\u{00A0}data", " 'team\u{00A0}data'"),
            ("team  data", " 'team  data'"),
        ];
        let mut rendered_args = Vec::with_capacity(shell_cases.len());
        let mut expected_concat = String::new();
        for (raw_branch, expected_sq) in shell_cases {
            let literal =
                crate::work_service::task_sync_conflict::format_shell_literal_arg(raw_branch);
            let rendered = crate::work_service::terminal_error_line(&literal);
            assert_eq!(
                rendered, literal,
                "CLI refusal renderer must preserve copyable recovery literal verbatim for {raw_branch:?}"
            );
            assert!(
                !rendered.contains('\u{200D}') && !rendered.contains('\u{00A0}'),
                "rendered recovery literal must keep ZWJ/NBSP out of terminal output: {rendered}"
            );
            rendered_args.push(rendered);
            expected_concat.push_str(expected_sq);
        }
        let joined_args = rendered_args.join(" ");
        #[cfg(windows)]
        let round_trip = {
            let output = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!("git rev-parse --sq-quote {joined_args}"),
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "PowerShell failed to pass {joined_args} to git: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        #[cfg(not(windows))]
        let round_trip = {
            let output = std::process::Command::new("sh")
                .args(["-c", &format!("git rev-parse --sq-quote {joined_args}")])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "sh failed to pass {joined_args} to git: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(
            round_trip.trim_end_matches(['\r', '\n']),
            expected_concat,
            "rendered shell literals {joined_args} must round-trip exact branches to native git"
        );
        let quoted = super::super::task_sync_conflict::format_resolve_conflict_command(
            &["sync".into()],
            "cid-1",
            "origin",
            "topic$team",
            true,
            false,
            None,
        );
        assert!(
            quoted.contains("'--branch=topic$team'") && quoted.contains("--no-push"),
            "expected shell-quoted branch and --no-push, got: {quoted}"
        );
        let quoted_abort = super::super::task_sync_conflict::format_abort_conflict_command(
            &["sync".into()],
            "cid-1",
            "topic$team",
            false,
        );
        assert!(
            quoted_abort.contains("'--branch=topic$team'") && quoted_abort.contains("--keep-files"),
            "expected shell-quoted branch in abort command, got: {quoted_abort}"
        );

        // Open a second conflict on a non-default branch `custom-data` with
        // `no_push: false` (push-enabled), resolve with `--no-push`, crash right
        // after CAS, and verify plain sync without `--no-push` is refused before
        // importing or pushing.
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/custom-data",
                receipt.local_head.as_str(),
            ],
        );
        git_push(
            &code,
            &[
                "push",
                "upstream",
                &format!("{}:refs/heads/custom-data", receipt.local_head),
            ],
        );
        let mut custom_task0 = read_task_doc(&code, &receipt.local_head, ids[0]);
        let mut resolved2 = custom_task0.clone();
        custom_task0.title = "Peer custom-data conflict".into();
        let mut custom_paths = std::collections::BTreeMap::new();
        custom_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&custom_task0).unwrap()),
        );
        let custom_tip = commit_fixture_paths_at_ref(
            &upstream,
            "refs/heads/custom-data",
            &receipt.local_head,
            &[receipt.local_head.as_str()],
            "peer custom-data edit",
            &custom_paths,
        );
        exchange.a.rename(&ids[..1], "Local custom-data conflict");
        let mut custom_open = sync_options();
        custom_open.remote = "upstream";
        custom_open.branch = "custom-data";
        custom_open.no_push = false;
        let err2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &custom_open, |_| {}),
            )
            .unwrap_err();
        let conflict2 = err2
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected custom-data conflict, got: {err2:#}"));
        let msg2 = conflict2.to_string();
        assert!(
            msg2.contains("--remote=upstream") && msg2.contains("--branch=custom-data"),
            "expected custom remote and branch in message, got: {msg2}"
        );
        resolved2.title = "Resolved custom-data task0".into();
        std::fs::write(
            conflict2
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved2).unwrap(),
        )
        .unwrap();

        // Resolve with explicit `--no-push` and crash right after CAS!
        AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| {
                bail!("simulated post-CAS crash on --no-push resolve")
            })));
        });
        let mut resolve2_nopush = sync_options();
        resolve2_nopush.remote = "upstream";
        resolve2_nopush.branch = "custom-data";
        resolve2_nopush.no_push = true;
        resolve2_nopush.conflict_action = SyncConflictAction::Resolve(conflict2.conflict_id());
        let crash2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve2_nopush, |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash2:#}").contains("simulated post-CAS crash on --no-push resolve"));

        // Plain sync WITHOUT `--no-push` MUST refuse recovery and MUST NOT push!
        let mut plain_push_retry = sync_options();
        plain_push_retry.remote = "upstream";
        plain_push_retry.branch = "custom-data";
        plain_push_retry.no_push = false;
        let refused_push = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_push_retry, |_| {}),
            )
            .unwrap_err();
        let refused_text = format!("{refused_push:#}");
        assert!(
            refused_text.contains("--no-push")
                && refused_text.contains("--remote=upstream")
                && refused_text.contains("--branch=custom-data"),
            "expected persisted --no-push refusal with full recovery command, got: {refused_text}"
        );
        // Remote `upstream` custom-data must still be at `custom_tip` (not pushed!).
        let upstream_tip = git_text(&upstream, &["rev-parse", "refs/heads/custom-data"]);
        assert_eq!(upstream_tip, custom_tip);

        // An unapplied resolution cannot be replayed offline. The pre-CAS
        // SQLite state and prepare-only binding both survive a failed fetch.
        let before_import = exchange.a.title(ids[0]);
        assert_ne!(before_import, resolved2.title);
        let upstream_offline = upstream.with_extension("offline");
        std::fs::rename(&upstream, &upstream_offline).unwrap();
        let mut plain_nopush_retry = sync_options();
        plain_nopush_retry.remote = "upstream";
        plain_nopush_retry.branch = "custom-data";
        plain_nopush_retry.no_push = true;
        let offline_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_nopush_retry, |_| {}),
            )
            .unwrap_err();
        let offline_text = format!("{offline_err:#}");
        assert!(
            offline_text.contains("Git could not observe the configured data branch"),
            "expected exact remote observe failure while offline, got: {offline_text}"
        );
        let plan = git_text(&code, &["rev-parse", "refs/engram/data/custom-data"]);
        let recorded = format!("SQLite recorded data commit {plan}");
        assert!(!offline_text.contains(&recorded), "{offline_text}");
        assert_eq!(exchange.a.title(ids[0]), before_import);
        std::fs::rename(&upstream_offline, &upstream).unwrap();

        // A pinned custom choice must be checked against the new peer
        // tree before SQLite imports it. The decoder can quote peer text.
        let other = read_task_doc(&code, &receipt.local_head, ids[1]);
        let path = format!("tasks/{}.json", ids[1].0);
        let mut invalid = serde_json::to_value(&other).unwrap();
        let private = "private-invalid-peer-lifecycle";
        invalid["lifecycle"] = private.into();
        let advance = |base: &str, bytes| {
            commit_fixture_paths_at_ref(
                &upstream,
                "refs/heads/custom-data",
                base,
                &[base],
                "Update unrelated peer task",
                &[(path.clone(), Some(bytes))].into(),
            )
        };
        let broken = advance(&custom_tip, serde_json::to_vec_pretty(&invalid).unwrap());
        for (name, options) in [
            ("plain-recovery", &plain_nopush_retry),
            ("explicit-recovery", &resolve2_nopush),
        ] {
            let directory = code.join(name);
            let mut output = TaskComparisonOutput::new(directory.clone());
            let error = sync_runtime()
                .block_on(exchange.a.service.sync_task_folder_with_comparisons(
                    &marker,
                    options,
                    |_| {},
                    Some(&mut output),
                ))
                .unwrap_err();
            let report = format!("{error:#}");
            assert!(
                !report.contains(private)
                    && report.contains("Peer validation failed")
                    && report.contains("validation.json")
                    && report.contains(conflict2.conflict_id())
                    && report.contains("--resolve-conflict")
                    && report.contains("--comparison-dir=")
                    && report.contains("--no-push"),
                "{report}"
            );
            assert!(output.write().unwrap());
            let detail: String =
                serde_json::from_slice(&std::fs::read(directory.join("validation.json")).unwrap())
                    .unwrap();
            assert!(detail.contains(private), "{detail}");
            assert_eq!(exchange.a.title(ids[0]), before_import);
            assert_eq!(
                git_text(&code, &["rev-parse", "refs/engram/data/custom-data"]),
                plan
            );
            assert_eq!(
                git_text(&upstream, &["rev-parse", "refs/heads/custom-data"]),
                broken
            );
        }
        let custom_tip = advance(&broken, crate::task_sync::pretty(&other).unwrap());

        // Allow validation, then interrupt after SQLite commits. An offline
        // retry in this second window must keep both the imported result
        // and the prepare-only binding until the exchange finishes.
        super::super::task_sync_conflict::AFTER_CONFLICT_IMPORT_BEFORE_CLEANUP.with(|slot| {
            slot.set(Some(Box::new(|| bail!("interrupted after custom import"))));
        });
        let interrupted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_nopush_retry, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{interrupted:#}").contains("interrupted after custom import"),
            "{interrupted:#}"
        );
        assert_eq!(exchange.a.title(ids[0]), resolved2.title);
        std::fs::rename(&upstream, &upstream_offline).unwrap();
        let offline_after_import = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_nopush_retry, |_| {}),
            )
            .unwrap_err();
        let report = format!("{offline_after_import:#}");
        assert!(
            report.contains("Git could not observe the configured data branch")
                && report.matches(&recorded).count() == 1
                && report.contains("Applied 1 task and 0 memories")
                && report.contains(&format!("task {}", ids[0].0))
                && !report.contains(&format!("task {}", ids[1].0)),
            "{report}"
        );
        assert_eq!(exchange.a.title(ids[0]), resolved2.title);
        // Restore remote connectivity and verify plain sync WITHOUT `--no-push`
        // is STILL refused because the prepare-only record survived the offline fetch!
        std::fs::rename(&upstream_offline, &upstream).unwrap();
        let still_refused = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_push_retry, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{still_refused:#}").contains("--no-push"),
            "expected persisted --no-push guard after offline fetch failure, got: {still_refused:#}"
        );
        assert_eq!(
            git_text(&upstream, &["rev-parse", "refs/heads/custom-data"]),
            custom_tip
        );

        // Retrying with `--no-push` while online completes cleanly, removes the
        // conflict state, and leaves `upstream` unpushed!
        let recovered2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &plain_nopush_retry, |_| {}),
            )
            .unwrap();
        assert!(!recovered2.pushed);
        let [prior] = recovered2.prior_imports.as_slice() else {
            panic!("expected the single verified resolution import: {recovered2:?}");
        };
        assert_eq!(prior.commit, plan);
        assert_eq!(prior.tasks, [ids[0]]);
        assert_eq!(prior.task_count, 1);
        assert_eq!(prior.memory_count, 0);
        assert_eq!(
            git_text(&upstream, &["rev-parse", "refs/heads/custom-data"]),
            custom_tip
        );
        assert!(
            load_conflict_state(
                &code,
                &common_dir,
                &exchange.tree.project.project_id,
                "custom-data",
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn memory_preflight_in_memory_enforces_max_key_limit() {
        let project = crate::ProjectId("test/preflight-key-limit".into());
        let mut selected = std::collections::BTreeMap::new();
        let dummy = crate::task_sync::memories::KeyHistory {
            format: crate::task_sync::memories::FORMAT.to_owned(),
            project_id: project.clone(),
            key: String::new(),
            head: crate::task_sync::memories::Head::Active { chain: Vec::new() },
            revisions: std::collections::BTreeMap::new(),
        };
        for i in 0..=crate::task_sync::memories::directory::MAX_KEYS {
            selected.insert(format!("k-{i}"), dummy.clone());
        }
        let err = crate::task_sync::memories::directory::preflight_component_in_memory(
            &std::collections::BTreeMap::new(),
            &selected,
            &project,
            None,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("memory key count limit exceeded"),
            "expected key count limit error, got: {err:#}"
        );
    }

    #[test]
    fn sync_export_refuses_moved_sqlite_folder_head_before_cas() {
        let (exchange, marker, _, initial_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let ids = exchange.ids();

        // Prepare a local edit so `export_sync_ref` builds a commit and enters
        // publication. Right before `publish_and_confirm_sync_ref_export_parts`,
        // advance SQLite's `FolderHead` (simulating a concurrent manual export).
        exchange.a.rename(&ids[..1], "Concurrent export target");
        let service_for_hook = exchange.a.service.clone();
        let code_for_hook = code.clone();
        let tip_for_hook = initial_tip.clone();
        BEFORE_EXPORT_PUBLISH.with(|slot| {
            slot.set(Some(Box::new(move || {
                let now = Utc::now();
                let profile = ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                };
                let plan = service_for_hook.plan_sync_ref_export(
                    &code_for_hook,
                    "refs/engram/data/engram-data",
                    &tip_for_hook,
                    &profile,
                    false,
                    now,
                )?;
                let next_head = plan
                    .admitted
                    .expect("concurrent export plan should produce a Written head")
                    .next_head;
                service_for_hook
                    .lock_store_at(now)?
                    .record_task_sync_folder_head(&next_head)?;
                Ok(())
            })));
        });

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::BaselineHeadMoved,
                    ..
                })
            ),
            "expected BaselineHeadMoved when SQLite FolderHead moved before CAS, got: {err:#}"
        );
        // `sync_ref` must remain untouched because `append_on` failed inside
        // SQLite's `BEGIN IMMEDIATE` transaction before CAS ran.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            initial_tip
        );
    }

    #[test]
    fn sync_export_intent_recovery_handles_newer_and_same_parent_written_heads() {
        let (exchange, marker, _, initial_head) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };

        // Part A: export confirms commit `exported_tip`, then a stale export
        // intent survives on disk (e.g. crash right before `remove_export_intent`)
        // AND a subsequent manual export records a newer `FolderDisk::Written`
        // head whose verified comparison basis is `exported_tip`.
        exchange
            .a
            .rename(&ids[..1], "Confirmed export before stale intent");
        let captured_intent = std::sync::Arc::new(std::sync::Mutex::new(None::<SyncExportIntent>));
        let captured_slot = captured_intent.clone();
        let common_for_hook = common_dir.clone();
        let project_for_hook = project_id.clone();
        AFTER_EXPORT_CONFIRM_BEFORE_IMPORT.with(|slot| {
            slot.set(Some(Box::new(move || {
                let intent =
                    load_export_intent(&common_for_hook, &project_for_hook, "engram-data")?
                        .context("expected export intent before confirming import")?;
                *captured_slot.lock().unwrap() = Some(intent);
                Ok(())
            })));
        });
        let confirmed = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_ne!(confirmed.local_head, initial_head);
        let stale_intent = captured_intent
            .lock()
            .unwrap()
            .take()
            .expect("captured export intent");

        // Record a newer manual `FolderDisk::Written` head from `confirmed.local_head`,
        // then restore the stale export intent on disk.
        exchange
            .a
            .rename(&ids[..1], "Newer manual export after confirm");
        let now = Utc::now();
        let newer_plan = exchange
            .a
            .service
            .plan_sync_ref_export(
                &code,
                "refs/engram/data/engram-data",
                &confirmed.local_head,
                &profile,
                false,
                now,
            )
            .unwrap();
        let newer_written = newer_plan
            .admitted
            .expect("manual export from confirmed tip should produce a Written head")
            .next_head;
        assert!(matches!(
            newer_written.disk,
            crate::storage::FolderDisk::Written { .. }
        ));
        exchange
            .a
            .service
            .lock_store_at(now)
            .unwrap()
            .record_task_sync_folder_head(&newer_written)
            .unwrap();
        save_export_intent_atomic(&common_dir, &stale_intent).unwrap();

        // Next sync MUST see `recorded_commit == Some(confirmed.local_head)` via
        // `task_sync_folder_import_basis`, drop the stale intent without trying
        // to reinstall the old provisional head, and export the newer title cleanly.
        let after_stale = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert!(
            load_export_intent(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "stale export intent must be removed once newer Written head confirms it"
        );
        assert_eq!(
            read_task_doc(&code, &after_stale.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );

        // Part B: crash right after CAS (before SQLite confirmation), then a
        // concurrent manual export records a `FolderDisk::Written` head from the
        // intent's original parent commit (`after_stale.local_head`). Recovery
        // MUST re-anchor `next_head.previous` to that `Written` head and finish
        // confirming the landed commit instead of wedging on `BaselineHeadMoved`.
        exchange
            .a
            .rename(&ids[..1], "Landed export awaiting re-anchor");
        AFTER_EXPORT_CAS_BEFORE_CONFIRM.with(|slot| {
            slot.set(Some(Box::new(|| {
                bail!("simulated post-CAS crash for re-anchor")
            })));
        });
        let crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crash:#}").contains("simulated post-CAS crash for re-anchor"));
        let pending_intent = load_export_intent(&common_dir, &project_id, "engram-data")
            .unwrap()
            .expect("pending export intent must survive post-CAS crash");
        assert_eq!(pending_intent.parent_oid, after_stale.local_head);

        // Make another local edit and record a concurrent manual `Written` head
        // from the same parent (`after_stale.local_head`) so `existing_head != intent.next_head`.
        exchange
            .a
            .rename(&ids[1..2], "Concurrent manual edit from same parent");
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/test-manual-parent",
                after_stale.local_head.as_str(),
            ],
        );
        let now2 = Utc::now();
        let same_parent_plan = exchange
            .a
            .service
            .plan_sync_ref_export(
                &code,
                "refs/engram/test-manual-parent",
                &after_stale.local_head,
                &profile,
                false,
                now2,
            )
            .unwrap();
        run(
            &code,
            &["update-ref", "-d", "refs/engram/test-manual-parent"],
        );
        let same_parent_written = same_parent_plan
            .admitted
            .expect("concurrent same-parent manual export should produce a Written head")
            .next_head;
        assert_ne!(same_parent_written, pending_intent.next_head);
        exchange
            .a
            .service
            .lock_store_at(now2)
            .unwrap()
            .record_task_sync_folder_head(&same_parent_written)
            .unwrap();

        let reanchored = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert!(
            load_export_intent(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "re-anchored export intent must be cleaned up after recovery"
        );
        assert_eq!(
            read_task_doc(&code, &reanchored.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );
        assert_eq!(
            read_task_doc(&code, &reanchored.local_head, ids[1]).title,
            exchange.a.title(ids[1])
        );
    }

    fn claim_before_merge_admission(
        exchange: &Exchange,
        held_id: WorkId,
    ) -> std::sync::Arc<std::sync::Mutex<Option<crate::WorkClaim>>> {
        let claim_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<crate::WorkClaim>));
        let claim_holder = claim_slot.clone();
        let db_for_claim = exchange.a.database().to_path_buf();
        BEFORE_DIVERGENT_MERGE_ADMIT.with(|slot| {
            slot.set(Some(Box::new(move || {
                let mut store = crate::storage::SqliteStore::open(&db_for_claim)?;
                let item = store.get_work_item(held_id)?;
                let claim = store.claim_work(
                    &crate::ClaimWorkRequest {
                        work_id: held_id,
                        expected_work_revision: item.revision,
                        expected_run_id: item.active_run_id,
                        holder: crate::SessionId("planner".into()),
                        ttl_seconds: 3600,
                        recovery_reason: None,
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "test_agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: None,
                            session_id: Some(crate::SessionId("planner".into())),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "concurrent claim before merge CAS".into(),
                        },
                        idempotency_key: format!("concurrent-claim-{}", held_id.0),
                        claimed_at: Utc::now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )?;
                *claim_holder.lock().unwrap() = Some(claim);
                Ok(())
            })));
        });

        claim_slot
    }

    fn strict_options() -> FolderSyncOptions<'static> {
        FolderSyncOptions {
            no_push: false,
            require_full_apply: true,
            ..sync_options()
        }
    }

    #[test]
    fn strict_sync_each_unapplied_group_independently_blocks_publication() {
        let task = WorkId(uuid::Uuid::now_v7());
        assert!(!has_unapplied_changes(&[], &[], &[]));
        assert!(has_unapplied_changes(
            &[TaskSyncTaskResult {
                task,
                status: TaskSyncTaskStatus::Held,
                reason: None,
                detail: None,
            }],
            &[],
            &[]
        ));
        assert!(has_unapplied_changes(
            &[],
            &[WithheldTask {
                task,
                blocked_by: WorkId(uuid::Uuid::now_v7()),
            }],
            &[]
        ));
        assert!(has_unapplied_changes(
            &[],
            &[],
            &[WithheldKey {
                key: "pending".into(),
                reason: "pending target".into(),
            }]
        ));
    }

    #[test]
    fn strict_sync_rechecks_hold_and_destination_after_rejected_push() {
        for change_target in [false, true] {
            let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
            let code = exchange.code();
            let ids = exchange.ids();
            let mut peer = read_task_doc(code, &base, ids[1]);
            peer.title = "Peer after observation".into();
            peer.priority = 0;
            let updated = commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/peer",
                &base,
                &[&base],
                "advance peer",
                &std::collections::BTreeMap::from([(
                    format!("tasks/{}.json", ids[1].0),
                    Some(crate::task_sync::pretty(&peer).unwrap()),
                )]),
            );
            exchange.a.rename(&ids[..1], "independent");
            let claim = (!change_target).then(|| claim_before_merge_admission(&exchange, ids[1]));
            let peer_repo = remote.clone();
            let advance = updated.clone();
            publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
                run(
                    &peer_repo,
                    &["update-ref", "refs/heads/engram-data", &advance, &base],
                );
                Ok(())
            })));
            if change_target {
                let checkout = code.to_owned();
                publication::AFTER_TRANSPORT.set(Some(Box::new(move || {
                    run(
                        &checkout,
                        &[
                            "remote",
                            "set-url",
                            "--push",
                            "origin",
                            checkout.to_str().unwrap(),
                        ],
                    );
                    Ok(())
                })));
            }
            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &strict_options(), |_| {}),
                )
                .unwrap_err();
            let status = err.downcast_ref::<PublicationStatus>().unwrap();
            assert_eq!(status.push_attempts, 1, "{err:#}");
            assert_eq!(status.publication, SyncPublication::Blocked);
            assert_eq!(
                git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
                updated
            );
            assert!(exchange.a.title(ids[0]).ends_with("independent"));
            if let Some(slot) = claim {
                assert!(format!("{err:#}").contains("active_run"), "{err:#}");
                exchange
                    .a
                    .release(&slot.lock().unwrap().take().unwrap(), Utc::now());
                let retry = FolderSyncOptions {
                    no_push: false,
                    ..sync_options()
                };
                let receipt = sync_runtime()
                    .block_on(exchange.a.service.sync_task_folder(&marker, &retry, |_| {}))
                    .unwrap();
                assert!(receipt.pushed);
                assert_eq!(receipt.publication_status.unwrap().push_attempts, 1);
                assert_eq!(exchange.a.title(ids[1]), peer.title);
                assert_eq!(
                    git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
                    receipt.local_head
                );
            } else {
                assert!(format!("{err:#}").contains("destination"), "{err:#}");
            }
        }
    }

    #[test]
    fn strict_sync_reports_the_final_rejection_when_both_leases_go_stale() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        exchange.a.rename(&exchange.ids()[..1], "pending edit");

        // Prepare both successors before entering the sync runtime. Each
        // admission hook only moves the branch after its tip was observed.
        let changes = std::collections::BTreeMap::new();
        let mut batch = FixtureBatch::new();
        let mark = batch.commit(&base, &[&base], "first advance", &changes);
        batch.commit(&mark, &[&mark], "second advance", &changes);
        let [first, second]: [String; 2] = batch.finish(&remote, Some(&remote)).try_into().unwrap();
        let branch = "refs/heads/engram-data";
        publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
            run(&remote, &["update-ref", branch, &first, &base]);
            publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
                run(&remote, &["update-ref", branch, &second, &first]);
                Ok(())
            })));
            Ok(())
        })));
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &strict_options(), |_| {}),
            )
            .unwrap_err();
        let status = err.downcast_ref::<PublicationStatus>().unwrap();
        assert_eq!(status.push_attempts, 2, "{err:#}");
        assert_eq!(status.publication, SyncPublication::Blocked);
        assert_eq!(status.application, SyncApplication::Unknown);
        assert!(status.attempted_commit.is_none());
        let diagnostic = format!("{err:#}");
        assert!(
            diagnostic.contains("local Git rejected the push"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("stale"), "{diagnostic}");
    }

    #[test]
    fn strict_sync_pins_transport_and_reports_concurrent_equality() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let code = exchange.code().to_owned();
        exchange.a.rename(&exchange.ids()[..1], "prepare");
        let sync = |options: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, options, |_| {}),
            )
        };
        let prepared = sync(&FolderSyncOptions {
            no_push: true,
            ..strict_options()
        })
        .unwrap();
        let candidate = prepared.local_head;
        git_push(
            &code,
            &["push", "origin", &format!("{candidate}:refs/heads/peer")],
        );
        let peer_repo = remote.clone();
        let advance = candidate.clone();
        publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
            run(
                &peer_repo,
                &["update-ref", "refs/heads/engram-data", &advance, &base],
            );
            // A late configuration change must not reroute the prepared
            // process or cause a second expansion of the admitted address.
            run(
                &code,
                &[
                    "config",
                    "url.missing.insteadOf",
                    peer_repo.to_str().unwrap(),
                ],
            );
            Ok(())
        })));
        let receipt = sync(&FolderSyncOptions {
            no_push: false,
            ..sync_options()
        })
        .unwrap();
        let status = receipt.publication_status.unwrap();
        assert_eq!(status.push_attempts, 1);
        assert_eq!(status.publication, SyncPublication::AlreadyEqual);
        assert!(!receipt.pushed);
        assert_eq!(receipt.remote_head.as_ref(), Some(&candidate));
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            candidate
        );

        // Require an actual update too. A receiver that does not support
        // push options would reject the late option if Git inherited it.
        let checkout = exchange.code().to_owned();
        run(&checkout, &["config", "--unset", "url.missing.insteadOf"]);
        run(
            &remote,
            &["config", "receive.advertisePushOptions", "false"],
        );
        exchange.a.rename(&exchange.ids()[..1], "advance");
        publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
            run(&checkout, &["config", "push.pushOption", "late"]);
            Ok(())
        })));
        let published = sync(&strict_options()).unwrap();
        assert_eq!(
            git_text(exchange.code(), &["config", "--get", "push.pushOption"]),
            "late"
        );
        assert_ne!(published.local_head, candidate);
        assert!(published.pushed);
        assert_eq!(published.publication_status.unwrap().push_attempts, 1);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            published.local_head
        );
    }

    #[test]
    fn strict_sync_overrides_url_specific_redirects_without_connecting() {
        let home = crate::test_support::temp_home().unwrap();
        let repo = home.path();
        run(repo, &["init", "--quiet"]);
        let address = "https://example.invalid/branch";
        run(
            repo,
            &["config", &format!("http.{address}.followRedirects"), "true"],
        );
        let query = ["config", "--get-urlmatch", "http.followRedirects", address];
        assert_eq!(git_text(repo, &query), "true");
        let mut command = ordinary::network(repo, &query)
            .bind_destination("isolated", address)
            .into_command();
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.join("absent-global-config"));
        let value = sync_runtime()
            .block_on(ordinary::checked_unbounded_local(
                command,
                "inspect effective Git redirect policy",
            ))
            .unwrap();
        assert_eq!(std::str::from_utf8(&value).unwrap().trim(), "false");
    }

    fn isolated_ref_update(
        repo: &Path,
        reference: &str,
        new_tip: &str,
        old_tip: &str,
    ) -> std::io::Result<std::process::Output> {
        let mut cmd = crate::task_sync::git::command(
            repo,
            &[
                "-c",
                "core.filesRefLockTimeout=0",
                "-c",
                "core.packedRefsTimeout=0",
                "-c",
                "reftable.lockTimeout=0",
                "update-ref",
                reference,
                new_tip,
                old_tip,
            ],
        );
        cmd.env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stderr(std::process::Stdio::piped());
        cmd.output()
    }
    fn ref_lock_contention(stderr_lower: &str, reference: &str) -> bool {
        // Files backend: `cannot lock ref 'refs/engram/data/engram-data'`
        // Reftable backend: `cannot lock ref 'refs/engram/data/engram-data'`
        // or repository-wide `cannot lock references` / `unable to create ...tables.list.lock`.
        (stderr_lower.contains("cannot lock ref") && stderr_lower.contains(reference))
            || stderr_lower.contains("cannot lock references")
            || stderr_lower.contains("tables.list.lock")
    }

    #[test]
    fn strict_sync_locks_both_local_refs_through_launch_and_releases_on_nonlaunch() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let legacy = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let code = exchange.code();
        let original = git_text(code, &["rev-parse", legacy]);
        exchange
            .a
            .rename(&exchange.ids()[..1], "pending publication");
        let sync = |options: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, options, |_| {}),
            )
        };
        let probe = |refuse: bool| {
            let checkout = code.to_owned();
            let old = original.clone();
            publication::BEFORE_LAUNCH.set(Some(Box::new(move || {
                // Started is durable. A writer ignoring Engram's lock must
                // still be unable to change either verified Git input.
                let candidate = git_text(&checkout, &["rev-parse", private]);
                assert_ne!(candidate, old);
                for (name, from, to) in [(legacy, &old, &candidate), (private, &candidate, &old)] {
                    let out = isolated_ref_update(&checkout, name, to, from)?;
                    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
                    assert!(
                        !out.status.success() && ref_lock_contention(&stderr, name),
                        "{name}: {stderr}"
                    );
                }
                ensure!(!refuse, "refused before native launch");
                Ok(())
            })));
        };
        probe(true);
        let error = sync(&strict_options()).unwrap_err();
        assert!(
            format!("{error:#}").contains("refused before native launch"),
            "{error:#}"
        );
        let status = error.downcast_ref::<PublicationStatus>().unwrap();
        assert_eq!(status.push_attempts, 0);
        assert_eq!(status.publication, SyncPublication::Blocked);
        assert!(status.attempted_commit.is_none());
        assert_eq!(git_text(&remote, &["rev-parse", legacy]), base);

        probe(false);
        let published = sync(&FolderSyncOptions {
            no_push: false,
            ..sync_options()
        })
        .unwrap();
        assert!(publication::BEFORE_LAUNCH.take().is_none());
        assert!(published.pushed);
        assert_eq!(published.publication_status.unwrap().push_attempts, 1);
        let candidate = published.local_head;
        assert_eq!(git_text(&remote, &["rev-parse", legacy]), candidate);
        assert_eq!(git_text(code, &["rev-parse", legacy]), original);
        for (name, from, to) in [
            (legacy, &original, &candidate),
            (private, &candidate, &original),
        ] {
            let out = isolated_ref_update(code, name, to, from).unwrap();
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn strict_sync_repairs_a_failed_prelaunch_flush_before_flagless_retry() {
        use crate::work_service::task_sync_conflict::{
            AFTER_PUBLICATION_RENAME, FAIL_PUBLICATION_WRITE,
        };

        for repair_fails in [false, true] {
            let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
            let branch = "refs/heads/engram-data";
            exchange
                .a
                .rename(&exchange.ids()[..1], "prepared before failure");
            let sync = |options: &FolderSyncOptions<'_>| {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(
                    &marker,
                    options,
                    |_| {},
                ))
            };
            publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
                AFTER_PUBLICATION_RENAME.set(Some(Box::new(move || {
                    FAIL_PUBLICATION_WRITE.set(repair_fails);
                    bail!("simulated flush failure after publication record installation")
                })));
                Ok(())
            })));
            let error = sync(&strict_options()).unwrap_err();
            assert!(
                format!("{error:#}").contains("simulated flush failure"),
                "{error:#}"
            );
            let status = error.downcast_ref::<PublicationStatus>().unwrap();
            assert_eq!(status.push_attempts, 0);
            assert_eq!(git_text(&remote, &["rev-parse", branch]), base);
            let candidate = git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            );
            assert_ne!(candidate, base);
            let retry = FolderSyncOptions {
                no_push: false,
                ..sync_options()
            };
            if repair_fails {
                assert!(
                    format!("{error:#}")
                        .contains("simulated failure before publication record installation")
                );
                assert_eq!(status.publication, SyncPublication::Indeterminate);
                assert_eq!(status.attempted_commit.as_deref(), Some(candidate.as_str()));
                let blocked = sync(&retry)
                    .unwrap_err()
                    .downcast::<PublicationStatus>()
                    .unwrap();
                assert_eq!(blocked.push_attempts, 0);
                assert_eq!(blocked.publication, SyncPublication::Indeterminate);
                assert_eq!(blocked.attempted_commit, status.attempted_commit);
                assert_eq!(git_text(&remote, &["rev-parse", branch]), base);
            } else {
                assert_eq!(status.publication, SyncPublication::Blocked);
                assert!(status.attempted_commit.is_none());
                // Recovery keeps the obligation and must plan again.
                exchange.a.rename(&exchange.ids()[1..], "after nonlaunch");
                let published = sync(&retry).unwrap();
                let settled = published.publication_status.unwrap();
                assert_eq!(settled.publication, SyncPublication::Pushed);
                assert_eq!(settled.push_attempts, 1);
                assert_ne!(published.local_head, candidate);
                assert_eq!(
                    git_text(&remote, &["rev-parse", branch]),
                    published.local_head
                );
            }
        }
    }

    #[test]
    fn strict_sync_distinguishes_nonlaunch_from_failed_setup_after_spawn() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let sync = |options: &FolderSyncOptions<'_>| {
            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, options, |_| {}),
                )
                .unwrap_err();
            err.downcast::<PublicationStatus>().unwrap()
        };
        let branch = "refs/heads/engram-data";
        exchange.a.rename(&exchange.ids()[..1], "pending dispatch");
        ordinary::MISSING_PUSH_PROGRAM.set(true);
        let missing = sync(&strict_options());
        assert_eq!(missing.push_attempts, 0);
        assert_eq!(missing.publication, SyncPublication::Blocked);
        assert!(missing.attempted_commit.is_none());
        assert_eq!(git_text(&remote, &["rev-parse", branch]), base);

        // Even if the launched child reaches the receiver, the receiver
        // cannot advance the branch. No rejection reaches the caller.
        run(&remote, &["config", "receive.hideRefs", branch]);
        let retry = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        ordinary::FAIL_PUSH_SETUP.set(true);
        let failed = sync(&retry);
        assert_eq!(failed.push_attempts, 1);
        assert_eq!(failed.publication, SyncPublication::Indeterminate);
        let candidate = git_text(
            exchange.code(),
            &["rev-parse", "refs/engram/data/engram-data"],
        );
        assert_eq!(failed.attempted_commit.as_deref(), Some(candidate.as_str()));
        assert_ne!(candidate, base);
        let blocked = sync(&retry);
        assert_eq!(blocked.push_attempts, 0);
        assert_eq!(blocked.publication, SyncPublication::Indeterminate);
        assert_eq!(blocked.attempted_commit, failed.attempted_commit);
        assert_eq!(git_text(&remote, &["rev-parse", branch]), base);
    }

    #[test]
    fn strict_sync_never_retries_an_unconfirmed_attempt_at_an_old_or_absent_tip() {
        for unborn in [false, true] {
            let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
            let branch = "refs/heads/engram-data";
            if unborn {
                run(&remote, &["update-ref", "-d", branch, &base]);
            }
            let sync = |options: &FolderSyncOptions<'_>| {
                sync_runtime().block_on(exchange.a.service.sync_task_folder(
                    &marker,
                    options,
                    |_| {},
                ))
            };
            let abort = FolderSyncOptions {
                conflict_action: SyncConflictAction::Abort {
                    id: "unopened",
                    mode: AbortConflictMode::KeepFiles,
                },
                ..strict_options()
            };
            assert!(
                format!("{:#}", sync(&abort).unwrap_err())
                    .contains("cannot start --require-full-apply")
            );
            let ids = exchange.ids();
            exchange.a.rename(&ids[..1], "unconfirmed");
            if unborn {
                // A complete remote rejection settles this attempt. The
                // next sync must validate the newer edit and dispatch again.
                run(&remote, &["config", "receive.hideRefs", branch]);
                let refused = sync(&strict_options()).unwrap_err();
                let status = refused.downcast_ref::<PublicationStatus>().unwrap();
                let diagnostic = format!("{refused:#}");
                assert!(
                    diagnostic.contains("publication rejected by the remote"),
                    "{diagnostic}"
                );
                assert!(!diagnostic.contains("hidden ref"), "{diagnostic}");
                assert_eq!(status.publication, SyncPublication::Blocked);
                assert_eq!(status.push_attempts, 1);
                assert!(status.attempted_commit.is_none());
                assert_eq!(
                    git_text(&remote, &["for-each-ref", "--format=%(objectname)", branch]),
                    ""
                );
                run(&remote, &["config", "--unset", "receive.hideRefs"]);
                exchange.a.rename(&ids[..1], "after rejection");
            }
            publication::INTERRUPT_DISPATCH.set(true);
            let interrupted = sync(&strict_options()).unwrap_err();
            assert!(
                format!("{interrupted:#}").contains("recorded attempt"),
                "{interrupted:#}"
            );
            let candidate = git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            );
            assert_ne!(candidate, base);
            if unborn {
                assert!(
                    read_task_doc(exchange.code(), &candidate, ids[0])
                        .title
                        .ends_with("after rejection")
                );
            }
            let edited = if unborn { ids[0] } else { ids[1] };
            exchange.a.rename(&[edited], "after interruption");
            let retry = FolderSyncOptions {
                no_push: false,
                ..sync_options()
            };
            let err = sync(&retry).unwrap_err();
            let status = err.downcast_ref::<PublicationStatus>().unwrap();
            assert_eq!(
                status.publication,
                SyncPublication::Indeterminate,
                "{err:#}"
            );
            assert_eq!(status.push_attempts, 0);
            assert!(exchange.a.title(edited).ends_with("after interruption"));
            assert_eq!(
                git_text(
                    exchange.code(),
                    &["rev-parse", "refs/engram/data/engram-data"]
                ),
                candidate
            );
            let observed = git_text(&remote, &["for-each-ref", "--format=%(objectname)", branch]);
            assert_eq!(observed, if unborn { "" } else { base.as_str() });
            assert_eq!(status.attempted_commit.as_deref(), Some(candidate.as_str()));

            // Uncertainty about publication need not stop local work.
            // A later preparation cannot replace the original attempt.
            let prepared = sync(&sync_options()).unwrap();
            assert_ne!(prepared.local_head, candidate);
            let json = serde_json::to_value(&prepared).unwrap();
            assert_eq!(json["publication"], "indeterminate");
            assert_eq!(json["attempted_commit"], candidate);
            assert_eq!(json["push_attempts"], 0);
            assert!(json.get("pushed").is_none());
            assert_eq!(
                git_text(&remote, &["for-each-ref", "--format=%(objectname)", branch]),
                observed
            );

            let mut peer = read_task_doc(exchange.code(), &base, ids[1]);
            peer.title = "new peer edit".into();
            let tip = commit_fixture_paths_at_ref(
                &remote,
                branch,
                &base,
                &[&base],
                "peer after interruption",
                &std::collections::BTreeMap::from([(
                    format!("tasks/{}.json", ids[1].0),
                    Some(crate::task_sync::pretty(&peer).unwrap()),
                )]),
            );
            if unborn {
                let imported = sync(&sync_options()).unwrap();
                assert_eq!(exchange.a.title(ids[1]), peer.title);
                let status = imported.publication_status.unwrap();
                assert_eq!(status.publication, SyncPublication::Indeterminate);
                assert_eq!(status.push_attempts, 0);
            } else {
                let conflict = sync(&sync_options()).unwrap_err();
                let id = conflict
                    .downcast_ref::<FolderGitConflict>()
                    .expect("peer edit must reach local reconciliation")
                    .conflict_id();
                let aborted = sync(&FolderSyncOptions {
                    conflict_action: SyncConflictAction::Abort {
                        id,
                        mode: AbortConflictMode::KeepFiles,
                    },
                    ..sync_options()
                })
                .unwrap();
                let json = serde_json::to_value(aborted).unwrap();
                assert_eq!(json["publication"], "indeterminate");
                assert_eq!(json["attempted_commit"], candidate);
                assert!(json.get("pushed").is_none());
            }
            let blocked = sync(&retry).unwrap_err();
            let status = blocked.downcast_ref::<PublicationStatus>().unwrap();
            assert_eq!(status.attempted_commit.as_deref(), Some(candidate.as_str()));
            assert_eq!(status.push_attempts, 0);
            assert_eq!(git_text(&remote, &["rev-parse", branch]), tip);
            assert!(exchange.a.title(edited).ends_with("after interruption"));
        }
    }

    #[test]
    fn strict_sync_does_not_recreate_a_branch_deleted_after_observation() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let branch = "refs/heads/engram-data";
        let peer_repo = remote.clone();
        exchange.a.rename(&exchange.ids()[..1], "preserved");
        publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
            run(&peer_repo, &["update-ref", "-d", branch, &base]);
            Ok(())
        })));
        let retry = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        for (options, attempts) in [(strict_options(), 1), (retry, 0)] {
            let err = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &options, |_| {}),
                )
                .unwrap_err();
            let status = err.downcast_ref::<PublicationStatus>().unwrap();
            assert_eq!(status.publication, SyncPublication::Blocked, "{err:#}");
            assert_eq!(status.push_attempts, attempts);
            assert_eq!(
                git_text(&remote, &["for-each-ref", "--format=%(objectname)", branch]),
                ""
            );
            assert!(exchange.a.title(exchange.ids()[0]).ends_with("preserved"));
        }
    }

    #[test]
    fn strict_sync_rechecks_local_planning_and_recovers_a_lost_push_response() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        exchange.a.rename(&ids[..1], "first edit");
        let writer =
            crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
        let later = ids[1];
        publication::BEFORE_ADMISSION.set(Some(Box::new(move || {
            writer.rename(&[later], "after preparation");
            Ok(())
        })));
        let sync = |options: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, options, |_| {}),
            )
        };
        let err = sync(&strict_options()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<PublicationStatus>()
                .unwrap()
                .push_attempts,
            0
        );
        assert!(format!("{err:#}").contains("local work changed"), "{err:#}");
        let current = || git_text(&remote, &["rev-parse", "refs/heads/engram-data"]);
        assert_eq!(current(), base);
        let retry = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let foreign = exchange.new_peer();
        let wrong = sync_runtime()
            .block_on(foreign.service.sync_task_folder(&marker, &retry, |_| {}))
            .unwrap_err();
        assert!(format!("{wrong:#}").contains("another store"), "{wrong:#}");
        assert_eq!(
            wrong
                .downcast_ref::<PublicationStatus>()
                .unwrap()
                .push_attempts,
            0
        );
        assert_eq!(current(), base);
        publication::AFTER_TRANSPORT.set(Some(Box::new(|| bail!("lost push response"))));
        let interrupted = sync(&retry).unwrap_err();
        let status = interrupted.downcast_ref::<PublicationStatus>().unwrap();
        assert_eq!(status.push_attempts, 1, "{interrupted:#}");
        assert_eq!(status.publication, SyncPublication::Indeterminate);
        let published = current();
        assert_ne!(published, base);
        assert_eq!(
            serde_json::to_value(status).unwrap()["attempted_commit"],
            published
        );
        assert_eq!(
            read_task_doc(exchange.code(), &published, later).title,
            exchange.a.title(later)
        );
        let recovered = sync(&retry).unwrap();
        let status = recovered.publication_status.unwrap();
        assert_eq!(status.push_attempts, 0);
        assert_eq!(status.publication, SyncPublication::AlreadyEqual);
        assert_eq!(recovered.local_head, published);
        assert_eq!(current(), published);
        assert!(sync(&retry).unwrap().publication_status.is_none());

        let record = ImportJournal::publication(
            &exchange.code().join(".git"),
            &exchange.tree.project.project_id,
            retry.branch,
        );
        record
            .write_record(&serde_json::json!({"dispatch": "Idle"}))
            .unwrap();
        exchange.a.rename(&ids[..1], "after recovery");
        let malformed = sync(&retry).unwrap_err();
        assert_eq!(
            malformed
                .downcast_ref::<PublicationStatus>()
                .unwrap()
                .push_attempts,
            0
        );
        assert!(format!("{malformed:#}").contains("invalid sync publication record"));
        assert_eq!(current(), published);
    }

    fn ordinary_sync(exchange: &Exchange, marker: &Path) -> Result<FolderSyncReceipt> {
        let options = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        sync_runtime().block_on(
            exchange
                .a
                .service
                .sync_task_folder(marker, &options, |_| {}),
        )
    }

    fn prepare_active_run_merge(
        exchange: &Exchange,
        marker: &Path,
        remote: &Path,
    ) -> (crate::WorkClaim, String) {
        let ids = exchange.ids();
        let active = ids[1];
        let claim = exchange.a.claim(active, Utc::now());
        let base = ordinary_sync(exchange, marker).unwrap().local_head;
        let branch = "refs/heads/engram-data";
        let mut peer = read_task_doc(exchange.code(), &base, active);
        peer.title = "Peer change".into();
        peer.priority = 2;
        let incoming = commit_fixture_paths_at_ref(
            remote,
            branch,
            &base,
            &[&base],
            "Peer edit",
            &[(
                format!("tasks/{}.json", active.0),
                Some(crate::task_sync::pretty(&peer).unwrap()),
            )]
            .into(),
        );
        exchange.a.rename(&ids[..1], "independent");
        (claim, incoming)
    }

    #[test]
    fn ordinary_merge_counts_a_deferred_push_only_after_launch() {
        for launched in [false, true] {
            let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
            let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
            let branch = "refs/heads/engram-data";
            if launched {
                // Keep the remote fixed even if the child reaches the receiver.
                run(&remote, &["config", "receive.hideRefs", branch]);
                ordinary::FAIL_PUSH_SETUP.set(true);
            } else {
                ordinary::MISSING_PUSH_PROGRAM.set(true);
            }
            let error = ordinary_sync(&exchange, &marker).unwrap_err();
            let message = format!("{error:#}");
            let candidate = git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            );
            assert!(
                message.contains(&format!("held_task={} reason=active_run", claim.work_id.0)),
                "{message}"
            );
            if launched {
                assert!(
                    message.contains(&format!("attempted_commit={candidate} publication=unknown")),
                    "{message}"
                );
                assert!(!message.contains("publication=blocked"), "{message}");
            } else {
                assert!(
                    message.contains(&format!("candidate_commit={candidate} publication=blocked")),
                    "{message}"
                );
                assert!(!message.contains("attempted_commit="), "{message}");
            }
            assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
        }
    }

    #[test]
    fn deferred_link_search_stops_at_the_first_blocking_edge() {
        let [held, outgoing, bridge, unrelated] =
            [1, 2, 3, 4].map(|n| WorkId(uuid::Uuid::from_u128(n)));
        for direct in [true, false] {
            let mut search = LinkSearch::new(&[held].into(), &[outgoing].into());
            let target = if direct { held } else { bridge };
            let mut reads = Vec::new();
            let result = (|| {
                search.follow(outgoing, outgoing, &[("prerequisite", target)])?;
                search.follow(held, held, &[("parent", unrelated)])?;
                search.finish(&mut |id| {
                    reads.push(id);
                    Ok(vec![("prerequisite", held)])
                })
            })();
            let error = result.unwrap_err();
            let link = error.downcast_ref::<LinkedHold>().unwrap();
            assert_eq!(link.start, outgoing.0);
            assert_eq!(link.owner, if direct { outgoing.0 } else { bridge.0 });
            assert_eq!(link.target, held.0);
            assert_eq!(reads, if direct { vec![] } else { vec![bridge] });
        }
    }

    #[test]
    fn ordinary_merge_confirms_the_claim_even_without_follow_up_files() {
        for reclaim in [false, true] {
            let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
            let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
            let active = claim.work_id;
            let fence = claim.fence;
            let writer =
                crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
            super::super::task_sync_conflict::AFTER_DEFERRED_MERGE.set(Some(Box::new(move || {
                writer.release(&claim, Utc::now());
                if reclaim {
                    holder_service(&writer, &claim).work_update_on(
                        Some(&active.0.to_string()),
                        crate::work_service::WorkUpdateInput::Claim {
                            ttl_seconds: Some(7200),
                            recovery_reason: None,
                            idempotency_key: String::new(),
                        },
                        Utc::now(),
                    )?;
                }
                Ok(())
            })));
            let result = ordinary_sync(&exchange, &marker);
            let tip = git_text(&remote, &["rev-parse", "refs/heads/engram-data"]);
            let candidate = git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            );
            assert_eq!(
                git_text(exchange.code(), &["show", "-s", "--format=%P", &candidate])
                    .split_whitespace()
                    .nth(1),
                Some(incoming.as_str())
            );
            if reclaim {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("active_run") && message.contains(&active.0.to_string()),
                    "{message}"
                );
                assert!(!message.contains("attempted_commit="), "{message}");
                assert_eq!(tip, incoming);
                let current = crate::SqliteStore::open(exchange.a.database())
                    .unwrap()
                    .current_work_claim(active)
                    .unwrap()
                    .unwrap();
                assert!(current.fence > fence);
            } else {
                let receipt = result.unwrap();
                assert!(
                    receipt.held_tasks.is_empty() && receipt.pushed,
                    "{receipt:?}"
                );
                assert_eq!(tip, candidate);
                assert_eq!(exchange.a.title(active), "Peer change");
            }
        }
    }

    #[test]
    fn ordinary_merge_rechecks_local_holds_when_a_rejected_push_refetches_the_same_tip() {
        #[derive(Clone, Copy)]
        enum Change {
            Edit,
            Link,
            Release,
            Renew,
            Reclaim,
        }
        use Change::{Edit, Link, Reclaim, Release, Renew};

        for change in [Edit, Link, Release, Renew, Reclaim] {
            let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
            let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
            let active = claim.work_id;
            let correction = exchange.ids()[0];
            let initial = claim.clone();
            let title = exchange.a.title(active);
            let branch = "refs/heads/engram-data";
            let advance = commit_fixture_paths_at_ref(
                &remote,
                "refs/heads/peer",
                &incoming,
                &[&incoming],
                "Transient peer advance",
                &std::collections::BTreeMap::new(),
            );
            let writer =
                crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
            let repo = remote.clone();
            let original = incoming.clone();
            BEFORE_DIVERGENT_MERGE_ADMIT.set(Some(Box::new(move || {
                // Race the first push, then restore the fixture tip before
                // refetch so only the SQLite side has changed on retry.
                run(&repo, &["update-ref", branch, &advance, &original]);
                AFTER_PUSH_REJECTION.set(Some(Box::new(move || {
                    run(&repo, &["update-ref", branch, &original, &advance]);
                    if matches!(change, Edit) {
                        revise_held_title(&writer, &claim, "private competing title");
                    }
                    if matches!(change, Link) {
                        writer.service.work_update_on(
                            Some(&correction.0.to_string()),
                            crate::work_service::WorkUpdateInput::AddPrerequisite {
                                prerequisite: active.0.to_string(),
                                idempotency_key: "link-after-rejection".into(),
                            },
                            Utc::now(),
                        )?;
                    }
                    if matches!(change, Release | Reclaim) {
                        writer.release(&claim, Utc::now());
                    }
                    if matches!(change, Renew | Reclaim) {
                        holder_service(&writer, &claim).work_update_on(
                            Some(&active.0.to_string()),
                            crate::work_service::WorkUpdateInput::Claim {
                                ttl_seconds: Some(7200),
                                recovery_reason: None,
                                idempotency_key: String::new(),
                            },
                            Utc::now(),
                        )?;
                    }
                    Ok(())
                })));
                Ok(())
            })));
            let result = ordinary_sync(&exchange, &marker);
            let candidate = git_text(
                exchange.code(),
                &["rev-parse", "refs/engram/data/engram-data"],
            );
            let tip = git_text(&remote, &["rev-parse", branch]);
            let current_claim = || {
                crate::SqliteStore::open(exchange.a.database())
                    .unwrap()
                    .current_work_claim(active)
                    .unwrap()
                    .unwrap()
            };
            let message = if matches!(change, Edit | Link | Reclaim) {
                let error = result.unwrap_err();
                assert_eq!(tip, incoming, "{error:#}");
                let message = format!("{error:#}");
                if matches!(change, Edit) {
                    assert_eq!(exchange.a.title(active), "private competing title");
                } else if matches!(change, Link) {
                    for expected in [
                        "local_planning_unpublished",
                        "prerequisite",
                        &correction.0.to_string(),
                        &active.0.to_string(),
                    ] {
                        assert!(message.contains(expected), "{message}");
                    }
                    assert_eq!(current_claim(), initial);
                    assert_eq!(exchange.a.title(active), title);
                    assert!(
                        read_task_doc(exchange.code(), &candidate, correction)
                            .prerequisites
                            .is_empty()
                    );
                } else {
                    assert!(current_claim().fence > initial.fence);
                }
                assert!(
                    message.contains(&format!("candidate_commit={candidate} publication=blocked")),
                    "{message}"
                );
                assert_eq!(message.matches("attempted_commit=").count(), 1);
                message
            } else {
                let receipt = result.unwrap();
                assert!(receipt.pushed, "{receipt:?}");
                assert_eq!(tip, candidate);
                if matches!(change, Renew) {
                    let renewed = current_claim();
                    assert!(renewed.revision > initial.revision);
                    assert_eq!(renewed.run_id, initial.run_id);
                    assert_eq!(renewed.holder, initial.holder);
                    assert_eq!(renewed.claim_id, initial.claim_id);
                    assert_eq!(renewed.fence, initial.fence);
                    assert_eq!(exchange.a.title(active), title);
                    assert_eq!(receipt.held_tasks.len(), 1);
                    let held = &receipt.held_tasks[0];
                    assert_eq!(held.task, active);
                    assert_eq!(held.reason.as_deref(), Some("active_run"));
                    assert_eq!(
                        read_task_doc(&remote, &tip, active),
                        read_task_doc(&remote, &incoming, active)
                    );
                } else {
                    assert!(receipt.held_tasks.is_empty(), "{receipt:?}");
                    assert_eq!(exchange.a.title(active), "Peer change");
                }
                let message = receipt.retry_notice.unwrap();
                assert!(
                    message.contains(&format!("attempted_commit={candidate} publication=pushed")),
                    "{message}"
                );
                assert!(!message.contains("publication=blocked"));
                message
            };
            assert!(
                message.contains(&format!(
                    "attempted_commit={candidate} publication=rejected"
                )),
                "{message}"
            );
            assert!(
                message.contains(&format!("held_task={} reason=active_run", active.0)),
                "{message}"
            );
            assert!(
                !message.contains("private competing title") && !message.contains("Peer change")
            );
        }
    }

    #[test]
    fn ordinary_merge_keeps_the_hold_and_both_rejections_after_release_on_retry() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
        let active = claim.work_id;
        let branch = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let advance = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/peer",
            &incoming,
            &[&incoming],
            "Race the first push",
            &std::collections::BTreeMap::new(),
        );
        let writer =
            crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
        let repo = remote.clone();
        let code = exchange.code().to_path_buf();
        let raced = advance.clone();
        let (send, receive) = std::sync::mpsc::channel();
        BEFORE_DIVERGENT_MERGE_ADMIT.set(Some(Box::new(move || {
            run(&repo, &["update-ref", branch, &raced, &incoming]);
            // The second admission follows the first push rejection.
            BEFORE_DIVERGENT_MERGE_ADMIT.set(Some(Box::new(move || {
                send.send(git_text(&code, &["rev-parse", private]))?;
                writer.release(&claim, Utc::now());
                run(&repo, &["config", "receive.hideRefs", branch]);
                Ok(())
            })));
            Ok(())
        })));
        let error = ordinary_sync(&exchange, &marker).unwrap_err();
        let first = receive.try_recv().unwrap_or_else(|_| panic!("{error:#}"));
        let second = git_text(exchange.code(), &["rev-parse", private]);
        assert_ne!(first, second, "{error:#}");
        assert_eq!(exchange.a.title(active), "Peer change", "{error:#}");
        assert_eq!(git_text(&remote, &["rev-parse", branch]), advance);
        let message = format!("{error:#}");
        for expected in [
            format!("local import at {first} deferred task edits. earlier_held_tasks=1"),
            format!("held_task={} reason=active_run", active.0),
            format!("attempted_commit={first} publication=rejected"),
            format!("attempted_commit={second} publication=rejected"),
        ] {
            assert!(message.contains(&expected), "{message}");
        }
        assert!(!message.contains("publication=blocked"), "{message}");
    }

    #[test]
    fn ordinary_merge_stops_on_a_competing_edit_during_export_confirmation() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
        let active = claim.work_id;
        let holder = claim.clone();
        let writer =
            crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
        BEFORE_DIVERGENT_MERGE_ADMIT.set(Some(Box::new(move || {
            // Force a follow-up export, then change the held task after its cut.
            writer.add("Another independent edit");
            AFTER_EXPORT_CONFIRM_BEFORE_IMPORT.set(Some(Box::new(move || {
                revise_held_title(&writer, &holder, "private local title");
                Ok(())
            })));
            Ok(())
        })));

        let Err(error) = ordinary_sync(&exchange, &marker) else {
            panic!("a newly competing edit must stop publication");
        };
        let message = format!("{error:#}");
        assert!(message.contains(&active.0.to_string()));
        let candidate = git_text(
            exchange.code(),
            &["rev-parse", "refs/engram/data/engram-data"],
        );
        assert!(message.contains("active_run"));
        assert!(message.contains(&format!("candidate_commit={candidate} publication=blocked")));
        assert!(!message.contains("attempted_commit="));
        assert!(!message.contains("private local title") && !message.contains("Peer change"));
        assert!(!message.contains("task_text_overlaps"));
        assert_eq!(exchange.a.title(active), "private local title");
        let tip = || git_text(&remote, &["rev-parse", "refs/heads/engram-data"]);
        assert_eq!(tip(), incoming);

        exchange.a.release(&claim, Utc::now());
        let retry = ordinary_sync(&exchange, &marker).unwrap_err();
        let conflict = retry.downcast_ref::<FolderGitConflict>().unwrap();
        assert_eq!(conflict.tasks.len(), 1);
        let file = conflict
            .conflict_worktree()
            .join(format!(".engram/tasks/{}.json", active.0));
        let markers = std::fs::read_to_string(file).unwrap();
        assert!(markers.contains("private local title") && markers.contains("Peer change"));
        assert_eq!(tip(), incoming);
    }

    #[test]
    fn ordinary_merge_rechecks_a_late_prerequisite_before_push() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let (claim, incoming) = prepare_active_run_merge(&exchange, &marker, &remote);
        let active = claim.work_id;
        let branch = "refs/heads/engram-data";
        let writer =
            crate::work_service::task_sync_folder_counts::Host::at(exchange.root(), "home-a");
        let (send, receive) = std::sync::mpsc::channel();
        BEFORE_DIVERGENT_MERGE_ADMIT.with(|slot| {
            slot.set(Some(Box::new(move || {
                let late = writer.add("Late dependent");
                writer.service.work_update_on(
                    Some(&late.0.to_string()),
                    crate::work_service::WorkUpdateInput::AddPrerequisite {
                        prerequisite: active.0.to_string(),
                        idempotency_key: "late-prerequisite".into(),
                    },
                    Utc::now(),
                )?;
                send.send(late)?;
                Ok(())
            })));
        });
        let error = ordinary_sync(&exchange, &marker).unwrap_err();
        let late = receive.try_recv().unwrap_or_else(|_| panic!("{error:#}"));
        // The completion-refusal renderer relies on this separate report.
        let mut counts = Vec::new();
        error
            .downcast_ref::<CommittedSyncImports>()
            .unwrap()
            .write_counts(&mut counts)
            .unwrap();
        let counts = String::from_utf8(counts).unwrap();
        assert!(
            counts.contains(&format!("held_task={} reason=active_run", active.0)),
            "{counts}"
        );
        assert!(counts.contains("publication=blocked"), "{counts}");
        assert!(!counts.contains(&late.0.to_string()), "{counts}");
        let message = format!("{error:#}");
        for expected in [
            "active_run",
            "prerequisite",
            &late.0.to_string(),
            &active.0.to_string(),
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
        exchange.a.release(&claim, Utc::now());
        let published = ordinary_sync(&exchange, &marker).unwrap();
        assert!(published.pushed);
        assert_eq!(
            read_task_doc(exchange.code(), &published.local_head, late).prerequisites,
            vec![active]
        );
    }

    #[test]
    fn ordinary_merge_does_not_defer_during_plain_conflict_recovery() {
        let (exchange, marker, remote, _) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let branch = "refs/heads/engram-data";
        let private = "refs/engram/data/engram-data";
        let options = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let sync = |opts: &FolderSyncOptions<'_>| {
            sync_runtime().block_on(exchange.a.service.sync_task_folder(&marker, opts, |_| {}))
        };
        exchange.a.claim(ids[1], Utc::now());
        let base = sync(&options).unwrap().local_head;
        let mut task = read_task_doc(exchange.code(), &base, ids[0]);
        task.title = "Peer choice".into();
        let path = format!("tasks/{}.json", task.id.0);
        let first = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Conflict",
            &[(path.clone(), Some(crate::task_sync::pretty(&task).unwrap()))].into(),
        );
        exchange.a.rename(&ids[..1], "Local choice");
        let error = sync(&options).unwrap_err();
        let conflict = error.downcast_ref::<FolderGitConflict>().unwrap();
        task.title = "Resolved".into();
        std::fs::write(
            conflict.conflict_worktree().join(".engram").join(path),
            crate::task_sync::pretty(&task).unwrap(),
        )
        .unwrap();
        // Keep the committed resolution open by rejecting its first push.
        run(&remote, &["config", "receive.hideRefs", branch]);
        let resolve = FolderSyncOptions {
            conflict_action: SyncConflictAction::Resolve(conflict.conflict_id()),
            no_push: false,
            ..sync_options()
        };
        let rejected = sync(&resolve).unwrap_err();
        assert_eq!(exchange.a.title(ids[0]), "Resolved", "{rejected:#}");
        let resolved = git_text(exchange.code(), &["rev-parse", private]);
        run(&remote, &["config", "--unset", "receive.hideRefs"]);
        let mut active = read_task_doc(exchange.code(), &base, ids[1]);
        active.priority = 2;
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &first,
            &[&first],
            "Edit active task",
            &[(
                format!("tasks/{}.json", active.id.0),
                Some(crate::task_sync::pretty(&active).unwrap()),
            )]
            .into(),
        );
        let retry = sync(&options).unwrap_err();
        assert!(format!("{retry:#}").contains("active_run"), "{retry:#}");
        assert_eq!(git_text(exchange.code(), &["rev-parse", private]), resolved);
        assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
    }

    #[test]
    fn sync_divergent_merge_keeps_the_concurrent_claim_fence_without_strict_mode() {
        let (exchange, marker, remote, base) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let mut peer = read_task_doc(exchange.code(), &base, ids[1]);
        peer.title = "Incoming edit".into();
        peer.priority = i32::from(peer.priority == 0);
        let branch = "refs/heads/engram-data";
        let incoming = commit_fixture_paths_at_ref(
            &remote,
            branch,
            &base,
            &[&base],
            "Peer edit",
            &[(
                format!("tasks/{}.json", peer.id.0),
                Some(crate::task_sync::pretty(&peer).unwrap()),
            )]
            .into(),
        );
        exchange.a.rename(&ids[..1], "Independent edit");
        let claim = claim_before_merge_admission(&exchange, peer.id);
        let options = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let error = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &options, |_| {}),
            )
            .unwrap_err();
        assert!(claim.lock().unwrap().is_some());
        assert!(format!("{error:#}").contains("active_run"), "{error:#}");
        assert_eq!(git_text(&remote, &["rev-parse", branch]), incoming);
        assert_ne!(exchange.a.title(peer.id), peer.title);
        let tip = git_text(
            exchange.code(),
            &["rev-parse", "refs/engram/data/engram-data"],
        );
        assert_ne!(
            read_task_doc(exchange.code(), &tip, peer.id).title,
            peer.title
        );
    }

    #[test]
    fn sync_divergent_merge_fences_concurrent_claim_before_cas() {
        let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        // Peer edits `ids[1]` on remote; local edits `ids[0]` so `merge-tree`
        // produces a clean divergent auto-merge commit touching `ids[1]`.
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer divergent update on task1".into();
        peer_task1.priority = 0;
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[base_tip.as_str()],
                "peer divergent edit on task1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        exchange
            .a
            .rename(&ids[..1], "Local divergent update on task0");

        // Part A: acquire an active claim on peer-edited `ids[1]` right before
        // the fenced merge-import + CAS transaction enters SQLite. Admission
        // MUST reject the hold BEFORE CAS, leaving `sync_ref` at the local
        // exported tip and opening NO isolated conflict directory.
        let claim_slot = claim_before_merge_admission(&exchange, ids[1]);

        let strict = FolderSyncOptions {
            require_full_apply: true,
            no_push: false,
            ..sync_options()
        };
        let hold_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &strict, |_| {}),
            )
            .unwrap_err();
        let status = hold_err.downcast_ref::<PublicationStatus>().unwrap();
        assert_eq!(status.push_attempts, 0);
        assert_eq!(status.publication, SyncPublication::Blocked);
        assert_eq!(
            git_text(&remote, &["rev-parse", "refs/heads/engram-data"]),
            peer_tip
        );
        assert!(
            matches!(
                hold_err.downcast_ref(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::ActiveRun,
                    ..
                })
            ),
            "{hold_err:#}"
        );
        assert!(
            hold_err.downcast_ref::<FolderGitConflict>().is_none(),
            "local hold rejection must not open an isolated conflict, got: {hold_err:#}"
        );
        assert!(
            format!("{hold_err:#}").contains("active_run"),
            "expected pre-CAS active_run hold rejection, got: {hold_err:#}"
        );
        let local_after_export = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        assert_ne!(local_after_export, base_tip);
        assert_ne!(
            read_task_doc(&code, &local_after_export, ids[1]).title,
            "Peer divergent update on task1",
            "sync_ref must stay at local export commit when fenced merge rejects a hold"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "no isolated conflict state may be created on local hold rejection"
        );

        // Release the concurrent claim before Part B.
        let claim = claim_slot.lock().unwrap().take().expect("claim acquired");
        exchange.a.release(&claim, Utc::now());

        // The peer commit was fetched but the local merge never committed.
        // A flagless retry must not mistake deletion for a new branch.
        let branch = "refs/heads/engram-data";
        run(&remote, &["update-ref", "-d", branch, &peer_tip]);
        let retry = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let refusal = sync_runtime()
            .block_on(exchange.a.service.sync_task_folder(&marker, &retry, |_| {}))
            .unwrap_err();
        assert!(
            format!("{refusal:#}").contains("branch disappeared"),
            "{refusal:#}"
        );
        let status = refusal.downcast_ref::<PublicationStatus>().unwrap();
        assert_eq!(status.push_attempts, 0);
        assert_eq!(status.publication, SyncPublication::Blocked);
        assert_eq!(
            git_text(&remote, &["for-each-ref", "--format=%(objectname)", branch]),
            ""
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_after_export
        );
        run(&remote, &["update-ref", branch, &peer_tip]);

        // Part B: advance `sync_ref` via `BEFORE_SYNC_REF_CAS` INSIDE SQLite's
        // `BEGIN IMMEDIATE` transaction (after `apply_on` has applied the peer's
        // task edit and before `atomic_sync_ref_tx_sync` runs CAS). Verify the
        // SQLite writer lock is live during CAS, SQLite rolls back the
        // uncommitted edit, and NO isolated conflict directory is opened.
        let code_for_race = code.clone();
        let competing_tip = peer_tip.clone();
        let db_for_cas = exchange.a.database().to_path_buf();
        BEFORE_SYNC_REF_CAS.with(|slot| {
            slot.set(Some(Box::new(move || {
                assert_sqlite_writer_lock_held(&db_for_cas);
                run(
                    &code_for_race,
                    &[
                        "update-ref",
                        "refs/engram/data/engram-data",
                        competing_tip.as_str(),
                    ],
                );
            })));
        });
        let cas_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            cas_err.downcast_ref::<FolderGitConflict>().is_none(),
            "competing sync_ref advance at CAS must not open an isolated conflict, got: {cas_err:#}"
        );
        assert!(
            format!("{cas_err:#}").contains("advance the sync branch reference"),
            "expected CAS failure inside BEGIN IMMEDIATE, got: {cas_err:#}"
        );
        assert_ne!(
            exchange.a.title(ids[1]),
            "Peer divergent update on task1",
            "SQLite must roll back uncommitted peer edit when fenced merge CAS fails"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none()
        );

        // Part C: restore `sync_ref` to `local_after_export` and verify clean
        // fenced merge succeeds, updates SQLite and `sync_ref` together.
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/engram-data",
                local_after_export.as_str(),
            ],
        );
        let merged = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_ne!(merged.local_head, local_after_export);
        assert_eq!(exchange.a.title(ids[1]), "Peer divergent update on task1");
        assert_eq!(
            read_task_doc(&code, &merged.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );
        assert_eq!(
            read_task_doc(&code, &merged.local_head, ids[1]).title,
            "Peer divergent update on task1"
        );
    }

    fn assert_sqlite_writer_lock_held(db: &Path) {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let err = conn
            .execute_batch("BEGIN IMMEDIATE")
            .expect_err("SQLite BEGIN IMMEDIATE writer lock must be held during Git CAS");
        assert!(
            matches!(
                err,
                rusqlite::Error::SqliteFailure(sqlite_err, _)
                    if sqlite_err.code == rusqlite::ErrorCode::DatabaseBusy
                        || sqlite_err.code == rusqlite::ErrorCode::DatabaseLocked
            ),
            "expected SQLITE_BUSY/SQLITE_LOCKED while writer lock is held, got: {err:?}"
        );
    }

    #[test]
    fn sync_divergent_merge_returns_local_store_contention_without_opening_conflict() {
        // 1. Verify contention classification distinguishes local store races,
        // local planning freshness refusals, and native SQLite I/O failures
        // from candidate-content refusals.
        assert!(is_local_merge_contention_error(&anyhow::Error::new(
            TaskSyncRefusal::BaselineHeadMoved.invalid("moved")
        )));
        assert!(is_local_merge_contention_error(&anyhow::Error::new(
            TaskSyncRefusal::DivergentPlanning.invalid(
                "local planning of w-abc changed since the last confirmed export or import; export and commit it"
            )
        )));
        assert!(is_local_merge_contention_error(&anyhow::Error::new(
            crate::storage::StoreError::ControlRequestExpired
        )));
        assert!(is_local_merge_contention_error(&anyhow::Error::new(
            crate::storage::StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        )));
        assert!(is_local_merge_contention_error(&anyhow::Error::new(
            crate::storage::StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                None,
            ))
        )));
        assert!(!is_local_merge_contention_error(&anyhow::Error::new(
            TaskSyncRefusal::InvalidGraph.invalid("cycle")
        )));
        assert!(!is_local_merge_contention_error(&anyhow::Error::new(
            TaskSyncRefusal::DivergentPlanning
                .invalid("shared_identity: a retained native note differs")
        )));

        // 2. Live divergent merge race: advance SQLite's `FolderHead` after
        // `run_task_sync_commit_from_ref` reads the baseline head and before it
        // acquires `BEGIN IMMEDIATE`. Sync MUST return `BaselineHeadMoved`
        // directly without opening an isolated conflict directory or moving
        // `sync_ref`.
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer divergent update during head race".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[base_tip.as_str()],
                "peer divergent edit for head race",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Arm `BEFORE_REF_IMPORT_SQLITE_LOCK` from inside
        // `BEFORE_DIVERGENT_MERGE_ADMIT` so it fires only on the
        // divergent-merge import, not on the startup or export imports.
        exchange.a.rename(&ids[..1], "Local divergent edit");
        let service_for_race = exchange.a.service.clone();
        let code_for_race = code.clone();
        let db_for_race = exchange.a.database().to_path_buf();
        let race_task_id = ids[0];
        BEFORE_DIVERGENT_MERGE_ADMIT.with(|slot| {
            slot.set(Some(Box::new(move || {
                BEFORE_REF_IMPORT_SQLITE_LOCK.with(|inner| {
                    inner.set(Some(Box::new(move || {
                        let current_tip = git_text(
                            &code_for_race,
                            &["rev-parse", "refs/engram/data/engram-data"],
                        );
                        let mut store = crate::storage::SqliteStore::open(&db_for_race)?;
                        let item = store.get_work_item(race_task_id)?;
                        store.revise_work(
                            &crate::ReviseWorkRequest {
                                work_id: race_task_id,
                                expected_revision: item.revision,
                                patch: crate::WorkRevisionPatch {
                                    title: Some("Concurrent local edit before merge lock".into()),
                                    ..Default::default()
                                },
                                authority: crate::WorkPlanningAuthority::Project,
                                actor: crate::ActorContext {
                                    actor_id: "planner".into(),
                                    actor_kind: "test_agent".into(),
                                    assurance: crate::domain::AssuranceLevel::Asserted,
                                    run_id: None,
                                    session_id: Some(crate::SessionId("planner".into())),
                                    source_tool: None,
                                    source_skill: None,
                                    provenance_chain: Vec::new(),
                                    reason: "simulate concurrent FolderHead move".into(),
                                },
                                idempotency_key: "concurrent-head-race-edit".into(),
                                updated_at: Utc::now(),
                            },
                            &crate::DevelopmentNoopRedactor,
                        )?;
                        drop(store);
                        let now = Utc::now();
                        let profile = ExportProfile {
                            include_notes: false,
                            origin_machine: None,
                        };
                        let plan = service_for_race.plan_sync_ref_export(
                            &code_for_race,
                            "refs/engram/data/engram-data",
                            &current_tip,
                            &profile,
                            false,
                            now,
                        )?;
                        let written = plan
                            .admitted
                            .expect("concurrent edit should yield Written head")
                            .next_head;
                        service_for_race
                            .lock_store_at(now)?
                            .record_task_sync_folder_head(&written)?;
                        Ok(())
                    })));
                });
                Ok(())
            })));
        });

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            err.downcast_ref::<FolderGitConflict>().is_none(),
            "BaselineHeadMoved must not open an isolated conflict directory, got: {err:#}"
        );
        assert!(
            matches!(
                err.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::BaselineHeadMoved,
                    ..
                })
            ),
            "expected BaselineHeadMoved directly from divergent merge, got: {err:#}"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "no isolated conflict state may be created on BaselineHeadMoved"
        );
        let tip_after_race = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        assert_ne!(
            read_task_doc(&code, &tip_after_race, ids[1]).title,
            "Peer divergent update during head race",
            "sync_ref must remain at local export tip on BaselineHeadMoved"
        );

        // 3. Live local planning freshness race: another local writer edits
        // peer-touched `ids[1]` after export and before the divergent merge
        // acquires `BEGIN IMMEDIATE`. `apply_on` returns
        // `TaskSyncRefusal::DivergentPlanning` ("local planning of ... changed
        // since the last confirmed export or import"), which MUST return
        // directly to retry without opening a spurious editable conflict.
        let db_for_freshness = exchange.a.database().to_path_buf();
        let peer_touched_id = ids[1];
        BEFORE_DIVERGENT_MERGE_ADMIT.with(|slot| {
            slot.set(Some(Box::new(move || {
                let mut store = crate::storage::SqliteStore::open(&db_for_freshness)?;
                let item = store.get_work_item(peer_touched_id)?;
                store.revise_work(
                    &crate::ReviseWorkRequest {
                        work_id: peer_touched_id,
                        expected_revision: item.revision,
                        patch: crate::WorkRevisionPatch {
                            title: Some("Concurrent local edit on peer-touched task1".into()),
                            ..Default::default()
                        },
                        authority: crate::WorkPlanningAuthority::Project,
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "test_agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: None,
                            session_id: Some(crate::SessionId("planner".into())),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "simulate concurrent local edit on touched task".into(),
                        },
                        idempotency_key: "concurrent-freshness-edit-task1".into(),
                        updated_at: Utc::now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )?;
                Ok(())
            })));
        });

        let freshness_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            freshness_err.downcast_ref::<FolderGitConflict>().is_none(),
            "local planning freshness refusal must not open an isolated conflict, got: {freshness_err:#}"
        );
        assert!(
            matches!(
                freshness_err.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::DivergentPlanning,
                    ..
                })
            ),
            "expected DivergentPlanning freshness refusal directly, got: {freshness_err:#}"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "no isolated conflict state may be created on local planning freshness refusal"
        );
    }

    #[test]
    fn sync_fast_forward_and_legacy_adoption_fence_admission_through_cas() {
        let (exchange, marker, _, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // 1. Remote fast-forward: peer advances `origin/engram-data` with an
        // edit on `ids[1]`. Use `BEFORE_SYNC_REF_CAS` to move `sync_ref` inside
        // SQLite's `BEGIN IMMEDIATE` transaction right before fast-forward CAS;
        // SQLite MUST roll back the peer edit cleanly.
        let mut ff_task1 = read_task_doc(&code, &base_tip, ids[1]);
        ff_task1.title = "Peer fast-forward task1".into();
        let mut ff_paths = std::collections::BTreeMap::new();
        ff_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&ff_task1).unwrap()),
        );
        let ff_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &ff_paths,
            ))
            .unwrap();
        let ff_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &ff_tree,
                &[base_tip.as_str()],
                "peer fast-forward edit on task1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{ff_tip}:refs/heads/engram-data"),
            ],
        );

        let code_for_ff = code.clone();
        let competing_ff = ff_tip.clone();
        let db_for_ff = exchange.a.database().to_path_buf();
        BEFORE_SYNC_REF_CAS.with(|slot| {
            slot.set(Some(Box::new(move || {
                assert_sqlite_writer_lock_held(&db_for_ff);
                run(
                    &code_for_ff,
                    &[
                        "update-ref",
                        "refs/engram/data/engram-data",
                        competing_ff.as_str(),
                    ],
                );
            })));
        });
        let ff_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{ff_err:#}").contains("advance the sync branch reference"),
            "expected fast-forward CAS failure inside BEGIN IMMEDIATE, got: {ff_err:#}"
        );
        assert_ne!(
            exchange.a.title(ids[1]),
            "Peer fast-forward task1",
            "SQLite must roll back uncommitted fast-forward import on CAS failure"
        );

        // Restore `sync_ref` to `base_tip` and verify clean fenced fast-forward
        // updates both SQLite and `sync_ref` together.
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/engram-data",
                base_tip.as_str(),
            ],
        );
        let ff_ok = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(ff_ok.local_head, ff_tip);
        assert_eq!(exchange.a.title(ids[1]), "Peer fast-forward task1");

        // 2. Legacy-descendant adoption: create a clean descendant L on legacy
        // `refs/heads/engram-data` editing `ids[0]`. Use `BEFORE_SYNC_REF_CAS`
        // to move `refs/heads/engram-data` back to `ff_tip` right before the
        // atomic `Verify(legacy_ref) + Update(sync_ref)` transaction inside
        // SQLite's `BEGIN IMMEDIATE` transaction; SQLite MUST roll back L's
        // edit and `sync_ref` MUST stay at `ff_tip`.
        let mut legacy_task0 = read_task_doc(&code, &ff_tip, ids[0]);
        legacy_task0.title = "Legacy descendant edit on task0".into();
        let mut legacy_paths = std::collections::BTreeMap::new();
        legacy_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&legacy_task0).unwrap()),
        );
        let legacy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&ff_tip),
                &legacy_paths,
            ))
            .unwrap();
        let legacy_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &legacy_tree,
                &[ff_tip.as_str()],
                "legacy descendant edit on task0",
            ))
            .unwrap();
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_tip.as_str()],
        );

        let checkout_for_legacy = exchange.checkout.clone();
        let reset_tip = ff_tip.clone();
        let db_for_legacy = exchange.a.database().to_path_buf();
        BEFORE_SYNC_REF_CAS.with(|slot| {
            slot.set(Some(Box::new(move || {
                assert_sqlite_writer_lock_held(&db_for_legacy);
                run(
                    &checkout_for_legacy,
                    &["update-ref", "refs/heads/engram-data", reset_tip.as_str()],
                );
            })));
        });
        let legacy_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{legacy_err:#}")
                .contains("adopt legacy descendant commit onto the sync branch reference"),
            "expected legacy-adoption atomic ref tx failure inside BEGIN IMMEDIATE, got: {legacy_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            ff_tip,
            "sync_ref must stay at ff_tip when legacy ref verification fails"
        );
        assert_ne!(
            exchange.a.title(ids[0]),
            "Legacy descendant edit on task0",
            "SQLite must roll back legacy adoption import when atomic ref tx fails"
        );

        // Restore legacy branch to `legacy_tip` and verify clean fenced adoption
        // advances both SQLite and `sync_ref` together.
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_tip.as_str()],
        );
        let adopted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(adopted.local_head, legacy_tip);
        assert_eq!(exchange.a.title(ids[0]), "Legacy descendant edit on task0");
    }

    #[test]
    fn sync_legacy_adoption_rejects_divergent_remote_memory_before_sqlite_commit() {
        let (exchange, marker, _, mem_base) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();

        // 1. Publish a shared base revision `rev1` of key `shared-fork-key` on both local and remote.
        let mut init_mem = sync_options();
        init_mem.include_memories = true;
        init_mem.no_push = false;

        let make_rev = |rev_id: &crate::ObjectId,
                        previous: Option<crate::ObjectId>,
                        body: &str,
                        actor: &str| {
            let body_sha256 = format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes())
            );
            crate::task_sync::memories::Revision {
                provenance: crate::task_sync::memories::ImportProvenance {
                    format: crate::task_sync::memories::FORMAT.to_owned(),
                    project_id: project_id.clone(),
                    key: "shared-fork-key".to_owned(),
                    revision_id: rev_id.clone(),
                    previous,
                    body_sha256,
                    retiring_target: None,
                    source_clear: false,
                    source: crate::task_sync::memories::Source {
                        actor_id: actor.to_owned(),
                        actor_kind: "human".to_owned(),
                        actor_context: None,
                        reason: "test memory revision".to_owned(),
                        remembered_at: Utc::now(),
                    },
                },
                body: body.to_owned(),
            }
        };

        let rev1_id = crate::ObjectId::mint();
        let rev1 = make_rev(&rev1_id, None, "Shared base memory body", "peer/base");
        let head1 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "shared-fork-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev1_id.clone()],
            },
        });
        let mut base_mem_paths = std::collections::BTreeMap::new();
        base_mem_paths.insert(
            "memories/shared-fork-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head1).unwrap()),
        );
        base_mem_paths.insert(
            format!("memories/shared-fork-key/{rev1_id}.json"),
            Some(serde_json::to_vec_pretty(&rev1).unwrap()),
        );
        let base_mem_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&mem_base),
                &base_mem_paths,
            ))
            .unwrap();
        let shared_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &base_mem_tree,
                &[mem_base.as_str()],
                "publish shared base memory rev1",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{shared_tip}:refs/heads/engram-data"),
            ],
        );
        let synced_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &init_mem, |_| {}),
            )
            .unwrap();
        assert_eq!(synced_base.local_head, shared_tip);

        // 2. Remote appends immutable successor `rev2_id` on `origin/engram-data`,
        // while the legacy branch `refs/heads/engram-data` writes DIFFERENT bytes
        // for the same `rev2_id` as a descendant of `shared_tip`.
        let rev2_id = crate::ObjectId::mint();
        let rev2_remote = make_rev(
            &rev2_id,
            Some(rev1_id.clone()),
            "Remote successor body",
            "peer/remote",
        );
        let head_rev2 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "shared-fork-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev1_id.clone(), rev2_id.clone()],
            },
        });
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            "memories/shared-fork-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head_rev2).unwrap()),
        );
        remote_paths.insert(
            format!("memories/shared-fork-key/{rev2_id}.json"),
            Some(serde_json::to_vec_pretty(&rev2_remote).unwrap()),
        );
        let remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&shared_tip),
                &remote_paths,
            ))
            .unwrap();
        let remote_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tree,
                &[shared_tip.as_str()],
                "remote appends memory rev2",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tip}:refs/heads/engram-data"),
            ],
        );

        let rev2_legacy = make_rev(
            &rev2_id,
            Some(rev1_id.clone()),
            "Legacy conflicting successor body",
            "peer/legacy",
        );
        let mut legacy_paths = std::collections::BTreeMap::new();
        legacy_paths.insert(
            "memories/shared-fork-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head_rev2).unwrap()),
        );
        legacy_paths.insert(
            format!("memories/shared-fork-key/{rev2_id}.json"),
            Some(serde_json::to_vec_pretty(&rev2_legacy).unwrap()),
        );
        let legacy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&shared_tip),
                &legacy_paths,
            ))
            .unwrap();
        let legacy_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &legacy_tree,
                &[shared_tip.as_str()],
                "legacy appends conflicting memory rev2",
            ))
            .unwrap();
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_tip.as_str()],
        );

        // 3. Sync MUST reject the legacy descendant's conflicting memory
        // revision against the fetched remote tip BEFORE mutating SQLite or
        // advancing `sync_ref`.
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &init_mem, |_| {}),
            )
            .unwrap_err();
        let err_text = format!("{err:#}");
        assert!(
            err_text.contains("immutable memory revision") && err_text.contains("shared-fork-key"),
            "expected memory immutability refusal for shared-fork-key, got: {err_text}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            shared_tip,
            "sync_ref must remain at shared_tip when legacy adoption hits remote memory conflict"
        );
        let read_session = crate::SessionId("planner".into());
        let read_actor = crate::ActorContext {
            actor_id: "planner".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(read_session.clone()),
            source_tool: None,
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "verify SQLite did not persist rejected legacy memory".into(),
        };
        let stored = exchange
            .a
            .service
            .read_store_at(Utc::now())
            .unwrap()
            .project_memory_full(
                &project_id,
                &read_session,
                &read_actor,
                "shared-fork-key",
                None,
            )
            .unwrap();
        assert_eq!(stored.revision, 1);
        assert_eq!(
            stored.body, "Shared base memory body",
            "SQLite must NOT persist the rejected legacy divergent memory revision"
        );
    }

    #[test]
    fn sync_conflict_resolve_rejects_remote_memory_collision_before_cas() {
        let (exchange, marker, _, base_tip) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;

        // 2. Peer edits `ids[0]` on remote; local edits `ids[0]` so sync opens
        // an isolated editable conflict on `ids[0]`.
        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0 for remote memory check".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[base_tip.as_str()],
                "peer edit task0",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        exchange
            .a
            .rename(&ids[..1], "Local conflicting task0 for remote memory check");
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));
        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // 3. While the conflict is open, remote advances on top of `peer_tip`
        // introducing memory revision `rev_id` on key `shared-resolve-key`.
        let rev_id = crate::ObjectId::mint();
        let make_rev = |body: &str, actor: &str| {
            let body_sha256 = format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes())
            );
            crate::task_sync::memories::Revision {
                provenance: crate::task_sync::memories::ImportProvenance {
                    format: crate::task_sync::memories::FORMAT.to_owned(),
                    project_id: project_id.clone(),
                    key: "shared-resolve-key".to_owned(),
                    revision_id: rev_id.clone(),
                    previous: None,
                    body_sha256,
                    retiring_target: None,
                    source_clear: false,
                    source: crate::task_sync::memories::Source {
                        actor_id: actor.to_owned(),
                        actor_kind: "human".to_owned(),
                        actor_context: None,
                        reason: "test colliding resolve memory revision".to_owned(),
                        remembered_at: Utc::now(),
                    },
                },
                body: body.to_owned(),
            }
        };
        let head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "shared-resolve-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev_id.clone()],
            },
        });
        let remote_rev = make_rev("Remote immutable body", "peer/remote");
        let mut remote_mem_paths = std::collections::BTreeMap::new();
        remote_mem_paths.insert(
            "memories/shared-resolve-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head).unwrap()),
        );
        remote_mem_paths.insert(
            format!("memories/shared-resolve-key/{rev_id}.json"),
            Some(serde_json::to_vec_pretty(&remote_rev).unwrap()),
        );
        let remote_mem_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_tip),
                &remote_mem_paths,
            ))
            .unwrap();
        let remote_mem_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_mem_tree,
                &[peer_tip.as_str()],
                "remote adds shared-resolve-key while conflict is open",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_mem_tip}:refs/heads/engram-data"),
            ],
        );

        // 4. Resolve `ids[0]` cleanly in the conflict directory AND write
        // DIFFERENT bytes for the same `rev_id` on `shared-resolve-key`.
        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0 with colliding memory".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        let mem_dir = conflict
            .conflict_worktree()
            .join(".engram/memories/shared-resolve-key");
        std::fs::create_dir_all(&mem_dir).unwrap();
        std::fs::write(
            mem_dir.join("head.json"),
            serde_json::to_vec_pretty(&head).unwrap(),
        )
        .unwrap();
        let conflicting_rev = make_rev("Local colliding body", "local/editor");
        std::fs::write(
            mem_dir.join(format!("{rev_id}.json")),
            serde_json::to_vec_pretty(&conflicting_rev).unwrap(),
        )
        .unwrap();

        // 5. `--resolve-conflict` MUST reject the colliding remote memory
        // revision BEFORE SQLite import or CAS, keeping `sync_ref` untouched
        // and the conflict `Open` so `--abort-conflict` still works.
        let mut resolve_opts = sync_options();
        resolve_opts.include_memories = true;
        resolve_opts.no_push = false;
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let resolve_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        let err_text = format!("{resolve_err:#}");
        assert!(
            err_text.contains("immutable memory revision")
                && err_text.contains("shared-resolve-key"),
            "expected remote memory immutability refusal before CAS, got: {err_text}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before,
            "sync_ref must stay at local_before when unpublished resolve collides with remote memory"
        );
        let state = load_conflict_state(&code, &common_dir, &project_id, "engram-data")
            .unwrap()
            .expect("conflict must remain Open after pre-CAS remote memory refusal");
        assert_eq!(state.phase, ConflictPhase::Open);
        assert_ne!(
            exchange.a.title(ids[0]),
            "Resolved task0 with colliding memory",
            "SQLite must not import the rejected conflict resolution"
        );

        // Verify `--abort-conflict --keep-files` still works cleanly because
        // the rejected merge never landed.
        let mut abort_opts = sync_options();
        abort_opts.conflict_action = SyncConflictAction::Abort {
            id: conflict.conflict_id(),
            mode: AbortConflictMode::KeepFiles,
        };
        let aborted = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &abort_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(aborted.local_head, local_before);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sync_conflict_resolve_rejects_unseen_remote_memory_retirement_before_cas() {
        let (exchange, marker, remote, mem_base) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        // 1. Publish active memory `retire-race-key` at `rev1` so local SQLite knows `rev1`.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;

        let make_rev = |key: &str,
                        rev_id: &crate::ObjectId,
                        previous: Option<crate::ObjectId>,
                        body: &str,
                        actor: &str| {
            let body_sha256 = format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes())
            );
            crate::task_sync::memories::Revision {
                provenance: crate::task_sync::memories::ImportProvenance {
                    format: crate::task_sync::memories::FORMAT.to_owned(),
                    project_id: project_id.clone(),
                    key: key.to_owned(),
                    revision_id: rev_id.clone(),
                    previous,
                    body_sha256,
                    retiring_target: None,
                    source_clear: false,
                    source: crate::task_sync::memories::Source {
                        actor_id: actor.to_owned(),
                        actor_kind: "human".to_owned(),
                        actor_context: None,
                        reason: "test memory retirement race".to_owned(),
                        remembered_at: Utc::now(),
                    },
                },
                body: body.to_owned(),
            }
        };

        let rev1_id = crate::ObjectId::mint();
        let rev1 = make_rev(
            "retire-race-key",
            &rev1_id,
            None,
            "Known revision 1",
            "peer/base",
        );
        let head1 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "retire-race-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev1_id.clone()],
            },
        });
        let mut base_paths = std::collections::BTreeMap::new();
        base_paths.insert(
            "memories/retire-race-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head1).unwrap()),
        );
        base_paths.insert(
            format!("memories/retire-race-key/{rev1_id}.json"),
            Some(serde_json::to_vec_pretty(&rev1).unwrap()),
        );
        let shared_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &mem_base,
            &[mem_base.as_str()],
            "publish retire-race-key rev1",
            &base_paths,
        );
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(synced.local_head, shared_tip);

        // 2. Peer and local both edit `ids[0]` so sync opens an isolated
        // conflict whose `incoming_parent` still has `retire-race-key` at `[rev1]`.
        let mut peer_task0 = exchange.tree.tasks[0].clone();
        peer_task0.title = "Peer conflicting task0 for retirement check".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let peer_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &shared_tip,
            &[shared_tip.as_str()],
            "peer edits task0",
            &peer_paths,
        );
        exchange
            .a
            .rename(&ids[..1], "Local conflicting task0 for retirement check");
        let conflict_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = conflict_err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {conflict_err:#}"));
        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // 3. While the conflict is open, remote advances with an unseen
        // successor `rev2_unseen` on `retire-race-key` PLUS an unrelated new
        // memory key `unrelated-peer-key`.
        let rev2_id = crate::ObjectId::mint();
        let rev2 = make_rev(
            "retire-race-key",
            &rev2_id,
            Some(rev1_id.clone()),
            "Unseen remote revision 2",
            "peer/remote",
        );
        let head2 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "retire-race-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev1_id.clone(), rev2_id.clone()],
            },
        });
        let unrelated_id = crate::ObjectId::mint();
        let unrelated_rev = make_rev(
            "unrelated-peer-key",
            &unrelated_id,
            None,
            "Unrelated divergent peer memory",
            "peer/remote",
        );
        let unrelated_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "unrelated-peer-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![unrelated_id.clone()],
            },
        });
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            "memories/retire-race-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&head2).unwrap()),
        );
        remote_paths.insert(
            format!("memories/retire-race-key/{rev2_id}.json"),
            Some(serde_json::to_vec_pretty(&rev2).unwrap()),
        );
        remote_paths.insert(
            "memories/unrelated-peer-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&unrelated_head).unwrap()),
        );
        remote_paths.insert(
            format!("memories/unrelated-peer-key/{unrelated_id}.json"),
            Some(serde_json::to_vec_pretty(&unrelated_rev).unwrap()),
        );
        let _remote_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &peer_tip,
            &[peer_tip.as_str()],
            "remote appends unseen rev2 on retire-race-key and unrelated key",
            &remote_paths,
        );

        // 4. Resolve `ids[0]` AND retire `retire-race-key` (tombstone) in the
        // isolated conflict directory. Both original-parent checks would pass
        // because local SQLite knows `rev1`, but the fetched divergent tip
        // holds unseen `rev2_id`.
        let mut resolved_task0 = exchange.tree.tasks[0].clone();
        resolved_task0.title = "Resolved task0 with concurrent retirement".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        let key_dir = conflict
            .conflict_worktree()
            .join(".engram/memories/retire-race-key");
        let saved_rev1_bytes = std::fs::read(key_dir.join(format!("{rev1_id}.json"))).unwrap();
        let saved_head1_bytes = std::fs::read(key_dir.join("head.json")).unwrap();
        std::fs::remove_file(key_dir.join(format!("{rev1_id}.json"))).unwrap();
        let tombstone_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "retire-race-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "local/editor".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "retire key during conflict resolve".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        std::fs::write(
            key_dir.join("head.json"),
            serde_json::to_vec_pretty(&tombstone_head).unwrap(),
        )
        .unwrap();

        let mut resolve_opts = sync_options();
        resolve_opts.include_memories = true;
        resolve_opts.no_push = false;
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        let err_text = format!("{err:#}");
        assert!(
            err_text.contains("retire-race-key"),
            "expected unseen-revision retirement refusal for retire-race-key, got: {err_text}"
        );
        // `sync_ref`, conflict state (`Open`), and SQLite active memory must
        // all remain untouched!
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before,
            "sync_ref must stay at local_before when retiring key with unseen remote revision"
        );
        let state = load_conflict_state(&code, &common_dir, &project_id, "engram-data")
            .unwrap()
            .expect("conflict must remain Open after retirement preflight refusal");
        assert_eq!(state.phase, ConflictPhase::Open);
        let read_session = crate::SessionId("planner".into());
        let read_actor = crate::ActorContext {
            actor_id: "planner".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(read_session.clone()),
            source_tool: None,
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "verify active memory survived refused retirement".into(),
        };
        let stored = exchange
            .a
            .service
            .read_store_at(Utc::now())
            .unwrap()
            .project_memory_full(
                &project_id,
                &read_session,
                &read_actor,
                "retire-race-key",
                None,
            )
            .unwrap();
        assert_eq!(stored.body, "Known revision 1");

        // 5. Restoring `retire-race-key` to active `[rev1]` (leaving the
        // divergent remote tip with `rev2` and `unrelated-peer-key`) MUST pass
        // the fetched-tip preflight, publish cleanly, and merge both `rev2` and
        // `unrelated-peer-key` into SQLite!
        std::fs::write(key_dir.join(format!("{rev1_id}.json")), &saved_rev1_bytes).unwrap();
        std::fs::write(key_dir.join("head.json"), &saved_head1_bytes).unwrap();
        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert!(resolved.pushed);
        let merged_key = exchange
            .a
            .service
            .read_store_at(Utc::now())
            .unwrap()
            .project_memory_full(
                &project_id,
                &read_session,
                &read_actor,
                "retire-race-key",
                None,
            )
            .unwrap();
        assert_eq!(merged_key.body, "Unseen remote revision 2");
        let unrelated_key = exchange
            .a
            .service
            .read_store_at(Utc::now())
            .unwrap()
            .project_memory_full(
                &project_id,
                &read_session,
                &read_actor,
                "unrelated-peer-key",
                None,
            )
            .unwrap();
        assert_eq!(unrelated_key.body, "Unrelated divergent peer memory");

        // 6. Verify valid peer-only retirements succeed on BOTH fast-forward
        // (`base == candidate_tip`) and divergent merge (`base != candidate_tip`).
        // 6a. Fast-forward: peer retires `unrelated-peer-key`, local fast-forwards.
        let peer_tombstone_a = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "unrelated-peer-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/remote".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "peer retires unrelated-peer-key".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let mut peer_ff_retire_paths = std::collections::BTreeMap::new();
        peer_ff_retire_paths.insert(
            "memories/unrelated-peer-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&peer_tombstone_a).unwrap()),
        );
        peer_ff_retire_paths.insert(
            format!("memories/unrelated-peer-key/{unrelated_id}.json"),
            None,
        );
        let peer_ff_retire_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &resolved.local_head,
            &[resolved.local_head.as_str()],
            "peer retires unrelated-peer-key",
            &peer_ff_retire_paths,
        );
        let ff_retired = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(ff_retired.local_head, peer_ff_retire_tip);
        assert!(matches!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "unrelated-peer-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 6b. Ordinary sync merge beside a peer-only retirement: peer retires
        // `retire-race-key` while local has an unpublished task edit (`ids[1]`);
        // local exports first and then merges the peer's tombstone cleanly.
        let peer_tombstone_b = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "retire-race-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/remote".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "peer retires retire-race-key on divergent tip".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let mut peer_div_retire_paths = std::collections::BTreeMap::new();
        peer_div_retire_paths.insert(
            "memories/retire-race-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&peer_tombstone_b).unwrap()),
        );
        peer_div_retire_paths.insert(format!("memories/retire-race-key/{rev1_id}.json"), None);
        peer_div_retire_paths.insert(format!("memories/retire-race-key/{rev2_id}.json"), None);
        let _peer_div_retire_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &peer_ff_retire_tip,
            &[peer_ff_retire_tip.as_str()],
            "peer retires retire-race-key",
            &peer_div_retire_paths,
        );
        exchange
            .a
            .rename(&ids[1..2], "Local unrelated task1 edit beside peer forget");
        let div_retired = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert!(div_retired.pushed);
        assert!(matches!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "retire-race-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 7. Exercise `divergent_memory_retirements` directly during
        // unpublished `--resolve-conflict` with a truly divergent remote tip
        // (`base != candidate_tip && base != remote_tip`) that holds a peer
        // tombstone:
        // (a) Candidate also retiring the same key with a DIFFERENT tombstone
        //     MUST fail BEFORE CAS (`Tombstone != Tombstone`).
        // (b) Restoring the key to active in the candidate MUST pass preflight
        //     (`Tombstone` in fetched beside `Active` in candidate) and merge
        //     the peer's tombstone cleanly!
        let tomb_key_rev_id = crate::ObjectId::mint();
        let tomb_key_rev = make_rev(
            "concurrent-tomb-key",
            &tomb_key_rev_id,
            None,
            "Active before concurrent forget",
            "peer/base",
        );
        let tomb_key_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "concurrent-tomb-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![tomb_key_rev_id.clone()],
            },
        });
        let mut tomb_base_paths = std::collections::BTreeMap::new();
        tomb_base_paths.insert(
            "memories/concurrent-tomb-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&tomb_key_head).unwrap()),
        );
        tomb_base_paths.insert(
            format!("memories/concurrent-tomb-key/{tomb_key_rev_id}.json"),
            Some(serde_json::to_vec_pretty(&tomb_key_rev).unwrap()),
        );
        let tomb_base_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &div_retired.local_head,
            &[div_retired.local_head.as_str()],
            "publish concurrent-tomb-key active",
            &tomb_base_paths,
        );
        let synced_tomb_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(synced_tomb_base.local_head, tomb_base_tip);

        // Open a conflict on `ids[0]` at `tomb_base_tip`.
        let mut peer_c2_task0 = read_task_doc(&code, &tomb_base_tip, ids[0]);
        let mut resolved_c2_task0 = peer_c2_task0.clone();
        peer_c2_task0.title = "Peer conflict2 task0".into();
        let mut peer_c2_paths = std::collections::BTreeMap::new();
        peer_c2_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_c2_task0).unwrap()),
        );
        let peer_c2_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tomb_base_tip,
            &[tomb_base_tip.as_str()],
            "peer edits task0 for tombstone conflict",
            &peer_c2_paths,
        );
        exchange.a.rename(&ids[..1], "Local conflict2 task0");
        let err_c2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let conflict2 = err_c2
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected second conflict, got: {err_c2:#}"));
        let local_before_c2 = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // While conflict2 is open, peer independently retires `concurrent-tomb-key`.
        let peer_tomb_c2 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "concurrent-tomb-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/remote".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "peer independent tombstone".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let mut remote_tomb_paths = std::collections::BTreeMap::new();
        remote_tomb_paths.insert(
            "memories/concurrent-tomb-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&peer_tomb_c2).unwrap()),
        );
        remote_tomb_paths.insert(
            format!("memories/concurrent-tomb-key/{tomb_key_rev_id}.json"),
            None,
        );
        let _remote_tomb_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &peer_c2_tip,
            &[peer_c2_tip.as_str()],
            "peer retires concurrent-tomb-key while conflict2 is open",
            &remote_tomb_paths,
        );

        // 7a: Resolve `ids[0]` AND write a DIFFERENT local tombstone for
        // `concurrent-tomb-key`; `--resolve-conflict` MUST refuse BEFORE CAS!
        resolved_c2_task0.title = "Resolved conflict2 task0".into();
        std::fs::write(
            conflict2
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_c2_task0).unwrap(),
        )
        .unwrap();
        let tomb_dir = conflict2
            .conflict_worktree()
            .join(".engram/memories/concurrent-tomb-key");
        let saved_tomb_rev =
            std::fs::read(tomb_dir.join(format!("{tomb_key_rev_id}.json"))).unwrap();
        let saved_tomb_head = std::fs::read(tomb_dir.join("head.json")).unwrap();
        std::fs::remove_file(tomb_dir.join(format!("{tomb_key_rev_id}.json"))).unwrap();
        let local_tomb_c2 = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "concurrent-tomb-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "local/editor".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "local differing tombstone".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        std::fs::write(
            tomb_dir.join("head.json"),
            serde_json::to_vec_pretty(&local_tomb_c2).unwrap(),
        )
        .unwrap();

        let mut resolve_c2_opts = sync_options();
        resolve_c2_opts.include_memories = true;
        resolve_c2_opts.no_push = false;
        resolve_c2_opts.conflict_action = SyncConflictAction::Resolve(conflict2.conflict_id());
        let tomb_collision_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_c2_opts, |_| {}),
            )
            .unwrap_err();
        let tomb_collision_text = format!("{tomb_collision_err:#}");
        assert!(
            tomb_collision_text.contains("different permanent retirement")
                && tomb_collision_text.contains("concurrent-tomb-key"),
            "expected differing tombstone refusal before CAS, got: {tomb_collision_text}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before_c2,
            "sync_ref must stay at local_before_c2 on competing tombstone"
        );
        let state_c2 = load_conflict_state(&code, &common_dir, &project_id, "engram-data")
            .unwrap()
            .expect("conflict2 must stay Open on competing tombstone");
        assert_eq!(state_c2.phase, ConflictPhase::Open);

        // 7b: Restore `concurrent-tomb-key` to active in the candidate so
        // `divergent_memory_retirements` sees (Tombstone in fetched, Active in
        // candidate) on a truly divergent pre-publication check -> MUST succeed
        // and adopt the peer's tombstone cleanly!
        std::fs::write(
            tomb_dir.join(format!("{tomb_key_rev_id}.json")),
            &saved_tomb_rev,
        )
        .unwrap();
        std::fs::write(tomb_dir.join("head.json"), &saved_tomb_head).unwrap();
        let resolved_c2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_c2_opts, |_| {}),
            )
            .unwrap();
        assert!(resolved_c2.pushed);
        assert!(matches!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "concurrent-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));
    }

    fn assert_concurrent_info_exclude_negations_refused(
        exchange: &Exchange,
        marker: &Path,
        code: &Path,
        common_dir: &Path,
        project_id: &crate::ProjectId,
        info_exclude: &Path,
    ) {
        // Mid-merge `info/exclude` replacement: `info/exclude` starts with
        // `/.engram-conflicts/`, then a concurrent edit during scratch merge
        // replaces that positive rule with `!/.engram-conflicts/` while
        // `sync_ref` stays fixed -> conflict opening never mutates
        // `info/exclude`, detects the negation via the read-only probe, and
        // refuses with `info/exclude` untouched, no `.engram-conflicts/`, no
        // `Opening` state, and no leaked pin ref!
        std::fs::write(info_exclude, "/.engram-conflicts/\n").unwrap();
        let info_exclude_for_hook = info_exclude.to_path_buf();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_MATERIALIZE.with(|slot| {
            slot.set(Some(Box::new(move || {
                std::fs::write(&info_exclude_for_hook, "!/.engram-conflicts/\n")?;
                Ok(())
            })));
        });
        let replace_exclude_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let replace_exclude_text = format!("{replace_exclude_err:#}");
        assert!(
            replace_exclude_text.contains(".engram-conflicts/")
                && replace_exclude_text.contains("not effectively ignored"),
            "expected refusal when info/exclude replaces positive rule with negation mid-merge, got: {replace_exclude_text}"
        );
        assert_eq!(
            std::fs::read_to_string(info_exclude).unwrap(),
            "!/.engram-conflicts/\n",
            "conflict opening must leave user-owned info/exclude untouched when an explicit negation is present"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            ".engram-conflicts must not be created when info/exclude replaced positive rule with negation"
        );
        assert!(
            load_conflict_state(code, common_dir, project_id, "engram-data")
                .unwrap()
                .is_none()
        );
        let pin_refs = git_text(
            code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pin_refs.is_empty(),
            "incoming pin ref must be cleaned up when info/exclude negation override fails, found: {pin_refs}"
        );

        // Post-guard root `.gitignore` negation: `info/exclude` starts empty
        // (no `/.engram-conflicts/`), the ref guard is acquired, and a
        // concurrent root `.gitignore` negation arrives AFTER
        // `HeldSyncRefGuard` is acquired -> MUST refuse under the guard BEFORE
        // creating `.engram-conflicts/` or persisting `Opening`, leaving
        // `info/exclude` untouched and cleaning up the pin!
        std::fs::write(info_exclude, "").unwrap();
        let gitignore = code.join(".gitignore");
        let gitignore_post_guard = gitignore.clone();
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_REF_GUARD_ACQUIRED.with(|slot| {
            slot.set(Some(Box::new(move || {
                std::fs::write(&gitignore_post_guard, "!/.engram-conflicts/\n")?;
                Ok(())
            })));
        });
        let post_guard_gitignore_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let post_guard_gitignore_text = format!("{post_guard_gitignore_err:#}");
        assert!(
            post_guard_gitignore_text.contains(".engram-conflicts/")
                && post_guard_gitignore_text.contains("not effectively ignored"),
            "expected refusal when root .gitignore negation arrives after ref guard acquisition, got: {post_guard_gitignore_text}"
        );
        assert_eq!(
            std::fs::read_to_string(info_exclude).unwrap(),
            "",
            "conflict opening must leave user-owned info/exclude untouched"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            ".engram-conflicts must not be created when post-guard .gitignore negation is detected"
        );
        assert!(
            load_conflict_state(code, common_dir, project_id, "engram-data")
                .unwrap()
                .is_none()
        );
        let pin_refs = git_text(
            code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pin_refs.is_empty(),
            "incoming pin ref must be cleaned up when post-guard .gitignore negation fails, found: {pin_refs}"
        );
        std::fs::remove_file(&gitignore).unwrap();

        // Post-guard `info/exclude` negation: `info/exclude` starts empty and
        // an external editor saves `!/.engram-conflicts/` after
        // `HeldSyncRefGuard` is acquired -> conflict opening never writes or
        // rewrites `info/exclude`, detects the negation before creating
        // `.engram-conflicts/`, and leaves `info/exclude` equal to
        // `!/.engram-conflicts/\n`!
        std::fs::write(info_exclude, "").unwrap();
        let info_exclude_post_guard = info_exclude.to_path_buf();
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_REF_GUARD_ACQUIRED.with(|slot| {
            slot.set(Some(Box::new(move || {
                std::fs::write(&info_exclude_post_guard, "!/.engram-conflicts/\n")?;
                Ok(())
            })));
        });
        let post_guard_exclude_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let post_guard_exclude_text = format!("{post_guard_exclude_err:#}");
        assert!(
            post_guard_exclude_text.contains(".engram-conflicts/")
                && post_guard_exclude_text.contains("not effectively ignored"),
            "expected refusal when external editor writes info/exclude negation after ref guard acquisition, got: {post_guard_exclude_text}"
        );
        assert_eq!(
            std::fs::read_to_string(info_exclude).unwrap(),
            "!/.engram-conflicts/\n",
            "post-guard concurrent negation in info/exclude must preserve user rule precedence"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            ".engram-conflicts must not be created when post-guard info/exclude negation is detected"
        );
        assert!(
            load_conflict_state(code, common_dir, project_id, "engram-data")
                .unwrap()
                .is_none()
        );
        let pin_refs = git_text(
            code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pin_refs.is_empty(),
            "incoming pin ref must be cleaned up when post-guard info/exclude negation fails, found: {pin_refs}"
        );
    }

    #[test]
    fn sync_conflict_open_refuses_when_conflicts_dir_not_ignored() {
        let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        // Set up a genuine task conflict on `ids[0]`.
        let mut peer_task0 = exchange.tree.tasks[0].clone();
        peer_task0.title = "Peer task0 for ignore check".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let _peer_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "peer edits task0 for ignore check",
            &peer_paths,
        );
        exchange.a.rename(&ids[..1], "Local task0 for ignore check");

        // Case 1: `.gitignore` negates `/.engram-conflicts/` (higher precedence
        // than `.git/info/exclude`). Sync MUST refuse BEFORE creating
        // `.engram-conflicts/` or persisting conflict state!
        let gitignore = code.join(".gitignore");
        std::fs::write(&gitignore, "!/.engram-conflicts/\n").unwrap();
        let err1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let err1_text = format!("{err1:#}");
        assert!(
            err1_text.contains(".engram-conflicts/")
                && err1_text.contains("not effectively ignored"),
            "expected effective ignore refusal for .gitignore override, got: {err1_text}"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            ".engram-conflicts must not be created when not effectively ignored"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none()
        );

        // Case 2: Remove `.gitignore`, but put a later negation rule in
        // `.git/info/exclude` AFTER `/.engram-conflicts/`. Sync MUST STILL
        // refuse BEFORE creating `.engram-conflicts/`!
        std::fs::remove_file(&gitignore).unwrap();
        let info_exclude = common_dir.join("info").join("exclude");
        std::fs::write(&info_exclude, "/.engram-conflicts/\n!/.engram-conflicts/\n").unwrap();
        let err2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let err2_text = format!("{err2:#}");
        assert!(
            err2_text.contains(".engram-conflicts/")
                && err2_text.contains("not effectively ignored"),
            "expected effective ignore refusal for info/exclude negation, got: {err2_text}"
        );
        assert!(!code.join(CONFLICTS_DIR_NAME).exists());
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none()
        );

        // Case 2b: `.engram-conflicts/` is ignored at the start of conflict
        // opening, then a concurrent `.gitignore` edit unignores it during the
        // scratch merge before destination creation -> MUST fail BEFORE creating
        // `.engram-conflicts/`, persisting `Opening`, or leaking the pin ref!
        std::fs::write(&info_exclude, "/.engram-conflicts/\n").unwrap();
        let gitignore_for_hook = gitignore.clone();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_MATERIALIZE.with(|slot| {
            slot.set(Some(Box::new(move || {
                std::fs::write(&gitignore_for_hook, "!/.engram-conflicts/\n")?;
                Ok(())
            })));
        });
        let mid_merge_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let mid_merge_text = format!("{mid_merge_err:#}");
        assert!(
            mid_merge_text.contains(".engram-conflicts/")
                && mid_merge_text.contains("not effectively ignored"),
            "expected pre-materialization re-check refusal for mid-merge .gitignore override, got: {mid_merge_text}"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            ".engram-conflicts must not be created when unignored before materialization"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none()
        );
        let pin_refs = git_text(
            &code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pin_refs.is_empty(),
            "incoming pin ref must be cleaned up when pre-materialization ignore check fails, found: {pin_refs}"
        );
        std::fs::remove_file(&gitignore).unwrap();
        assert_concurrent_info_exclude_negations_refused(
            &exchange,
            &marker,
            &code,
            &common_dir,
            &project_id,
            &info_exclude,
        );

        // Case 2c: A pre-existing `.engram-conflicts/.gitignore` that is empty
        // or permissive (even while `info/exclude` still ignores
        // `/.engram-conflicts/`) MUST be refused BEFORE persisting `Opening`,
        // creating `<conflict_id>`, or leaking an incoming pin!
        for permissive in ["", "*.tmp\n", "*\n!*.json\n", "*\r\r\n", "*\r"] {
            let err = crate::work_service::task_sync_conflict::validate_conflicts_gitignore_bytes(
                &code,
                permissive.as_bytes(),
            )
            .unwrap_err();
            let rejection_text = format!("{err:#}");
            assert!(
                rejection_text.contains("does not independently ignore all conflict files"),
                "expected refusal for permissive inner .gitignore ({permissive:?}), got: {rejection_text}"
            );
        }
        std::fs::write(&info_exclude, "/.engram-conflicts/\n").unwrap();
        let conflicts_dir = code.join(CONFLICTS_DIR_NAME);
        std::fs::create_dir_all(&conflicts_dir).unwrap();
        let inner_gitignore = conflicts_dir.join(".gitignore");
        std::fs::write(&inner_gitignore, "*\n!*.json\n").unwrap();
        let permissive_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let permissive_text = format!("{permissive_err:#}");
        assert!(
            permissive_text.contains("does not independently ignore all conflict files"),
            "expected refusal for permissive inner .gitignore, got: {permissive_text}"
        );
        assert!(
            load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none()
        );
        let inner_entries: Vec<_> = std::fs::read_dir(&conflicts_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            inner_entries,
            vec![std::ffi::OsString::from(".gitignore")],
            "no <conflict_id> directory may be created when inner .gitignore is permissive"
        );
        let pin_refs = git_text(
            &code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/conflicts/",
            ],
        );
        assert!(
            pin_refs.is_empty(),
            "incoming pin ref must be cleaned up when inner .gitignore is permissive, found: {pin_refs}"
        );
        std::fs::remove_dir_all(&conflicts_dir).unwrap();

        // Case 3: User-owned `.git/info/exclude` has arbitrary custom rules
        // without `/.engram-conflicts/` (and without a trailing newline), AND
        // a concurrent root `.gitignore` negation arrives right between
        // `Opening` persistence and plaintext materialization -> conflict
        // opening MUST preserve `.git/info/exclude` byte-identically, AND
        // because `ensure_confined_conflicts_root` already installed and
        // fsynced `.engram-conflicts/.gitignore` (`*\n`), `git status` and
        // `git add -A` STILL ignore `.engram-conflicts/` and every materialized
        // conflict file!
        let custom_exclude = "# initial rule\n /.engram-conflicts/\n*.external-editor-rule";
        std::fs::write(&info_exclude, custom_exclude).unwrap();
        let gitignore_post_open = gitignore.clone();
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN.with(
            |slot| {
                slot.set(Some(Box::new(move || {
                    std::fs::write(
                        &gitignore_post_open,
                        "!/.engram-conflicts/\n!/.engram-conflicts/**\n",
                    )?;
                    Ok(())
                })));
            },
        );
        let err3 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        assert_eq!(
            std::fs::read_to_string(&info_exclude).unwrap(),
            custom_exclude,
            "successful conflict opening must permanently preserve user-owned info/exclude bytes"
        );
        assert!(
            err3.downcast_ref::<FolderGitConflict>().is_some(),
            "expected conflict to open once .engram-conflicts/ is ignored, got: {err3:#}"
        );
        assert_eq!(
            std::fs::read_to_string(code.join(CONFLICTS_DIR_NAME).join(".gitignore")).unwrap(),
            "*\n"
        );
        let status_after = git_text(
            &code,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        );
        assert!(
            !status_after.contains(CONFLICTS_DIR_NAME),
            "self-ignoring .engram-conflicts/.gitignore must keep conflict files hidden from git status even after concurrent root .gitignore negation, got: {status_after}"
        );
        let add_dry_run = git_text(&code, &["add", "-A", "-n"]);
        assert!(
            !add_dry_run.contains(CONFLICTS_DIR_NAME),
            "self-ignoring .engram-conflicts/.gitignore must keep conflict files hidden from git add -A, got: {add_dry_run}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sync_first_time_legacy_migration_rejects_competing_remote_tombstone_before_creating_ref() {
        use sha2::Digest as _;

        let (exchange, marker, remote, mem_base) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let legacy_data = exchange.checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();

        // Publish `mig-tomb-key` active on both local and remote.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;

        let rev_id = crate::ObjectId::mint();
        let body = "Active memory before first-time legacy migration";
        let body_sha256 = format!("{:x}", sha2::Sha256::digest(body.as_bytes()));
        let rev = crate::task_sync::memories::Revision {
            provenance: crate::task_sync::memories::ImportProvenance {
                format: crate::task_sync::memories::FORMAT.to_owned(),
                project_id: project_id.clone(),
                key: "mig-tomb-key".to_owned(),
                revision_id: rev_id.clone(),
                previous: None,
                body_sha256,
                retiring_target: None,
                source_clear: false,
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/base".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "seed active key".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
            body: body.to_owned(),
        };
        let active_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "mig-tomb-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev_id.clone()],
            },
        });
        let mut base_paths = std::collections::BTreeMap::new();
        base_paths.insert(
            "memories/mig-tomb-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&active_head).unwrap()),
        );
        base_paths.insert(
            format!("memories/mig-tomb-key/{rev_id}.json"),
            Some(serde_json::to_vec_pretty(&rev).unwrap()),
        );
        let base_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &mem_base,
            &[mem_base.as_str()],
            "publish mig-tomb-key active",
            &base_paths,
        );
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(synced.local_head, base_tip);

        // Commit a local tombstone directly onto legacy `refs/heads/engram-data`
        // (and check it out cleanly in `.engram-data`), push a DIFFERENT remote
        // tombstone to `origin`, and remove `refs/engram/data/engram-data` to
        // exercise the first-time legacy migration path.
        let make_tomb = |actor: &str, reason: &str| {
            serde_json::json!({
                "format": crate::task_sync::memories::FORMAT,
                "project_id": project_id,
                "key": "mig-tomb-key",
                "head": crate::task_sync::memories::Head::Tombstone {
                    source: crate::task_sync::memories::Source {
                        actor_id: actor.to_owned(),
                        actor_kind: "human".to_owned(),
                        actor_context: None,
                        reason: reason.to_owned(),
                        remembered_at: Utc::now(),
                    },
                },
            })
        };
        let mut local_tomb_paths = std::collections::BTreeMap::new();
        local_tomb_paths.insert(
            "memories/mig-tomb-key/head.json".to_owned(),
            Some(
                serde_json::to_vec_pretty(&make_tomb("local/legacy", "legacy local forget"))
                    .unwrap(),
            ),
        );
        local_tomb_paths.insert(format!("memories/mig-tomb-key/{rev_id}.json"), None);
        let local_tomb_tip = commit_fixture_paths(
            &code,
            &common_dir,
            &base_tip,
            &[base_tip.as_str()],
            "legacy local tombstone",
            &local_tomb_paths,
        );
        run(&legacy_data, &["reset", "--hard", &local_tomb_tip]);

        let mut remote_tomb_paths = std::collections::BTreeMap::new();
        remote_tomb_paths.insert(
            "memories/mig-tomb-key/head.json".to_owned(),
            Some(
                serde_json::to_vec_pretty(&make_tomb("peer/remote", "remote peer forget")).unwrap(),
            ),
        );
        remote_tomb_paths.insert(format!("memories/mig-tomb-key/{rev_id}.json"), None);
        let _remote_tomb_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "remote peer tombstone",
            &remote_tomb_paths,
        );
        run(&code, &["update-ref", "-d", "refs/engram/data/engram-data"]);

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let err_text = format!("{err:#}");
        assert!(
            err_text.contains("different permanent retirement")
                && err_text.contains("mig-tomb-key"),
            "expected first-time legacy migration to reject competing remote tombstone, got: {err_text}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&code, "refs/engram/data/engram-data"))
                .unwrap()
                .is_none(),
            "sync_ref must not be created when first-time migration fails memory preflight"
        );
        let read_session = crate::SessionId("reader-session".into());
        let read_actor = crate::ActorContext {
            actor_id: "reader".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(read_session.clone()),
            source_tool: None,
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "verify memory state".into(),
        };
        assert!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "mig-tomb-key",
                    None,
                )
                .is_ok(),
            "SQLite must not retire mig-tomb-key when first-time migration fails preflight"
        );

        // Verify first-time migration fences SQLite importer admission and
        // `sync_ref` creation in one transaction: a legacy commit whose memory
        // history collides with local SQLite MUST fail BEFORE creating
        // `sync_ref` so resetting the legacy branch remains clean and repairable.
        exchange
            .a
            .service
            .remember_project_memory(
                "Local SQLite revision before migration".into(),
                Some("mig-sqlite-conflict-key".into()),
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        let fork_rev_id = crate::ObjectId::mint();
        let fork_body = "Incompatible legacy revision on same key";
        let fork_sha256 = format!("{:x}", sha2::Sha256::digest(fork_body.as_bytes()));
        let fork_rev = crate::task_sync::memories::Revision {
            provenance: crate::task_sync::memories::ImportProvenance {
                format: crate::task_sync::memories::FORMAT.to_owned(),
                project_id: project_id.clone(),
                key: "mig-sqlite-conflict-key".to_owned(),
                revision_id: fork_rev_id.clone(),
                previous: None,
                body_sha256: fork_sha256,
                retiring_target: None,
                source_clear: false,
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/legacy".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "seed incompatible legacy memory".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
            body: fork_body.to_owned(),
        };
        let fork_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "mig-sqlite-conflict-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![fork_rev_id.clone()],
            },
        });
        let mut fork_paths = std::collections::BTreeMap::new();
        fork_paths.insert(
            "memories/mig-sqlite-conflict-key/head.json".to_owned(),
            Some(serde_json::to_vec_pretty(&fork_head).unwrap()),
        );
        fork_paths.insert(
            format!("memories/mig-sqlite-conflict-key/{fork_rev_id}.json"),
            Some(serde_json::to_vec_pretty(&fork_rev).unwrap()),
        );
        let fork_tip = commit_fixture_paths(
            &code,
            &common_dir,
            &base_tip,
            &[base_tip.as_str()],
            "legacy commit incompatible with local SQLite memory",
            &fork_paths,
        );
        run(&legacy_data, &["reset", "--hard", &fork_tip]);
        let sqlite_refusal = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{sqlite_refusal:#}").contains("failed pre-CAS importer admission")
                && format!("{sqlite_refusal:#}").contains("mig-sqlite-conflict-key"),
            "expected first-time migration to fail SQLite importer admission before creating sync_ref, got: {sqlite_refusal:#}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&code, "refs/engram/data/engram-data"))
                .unwrap()
                .is_none(),
            "sync_ref must not be created when first-time migration fails SQLite importer admission"
        );

        // Reset the legacy checkout back to `base_tip` first, then configure
        // an ACTIVE worktree-local clean filter driver ONLY in the linked
        // legacy checkout (`config.worktree`, NOT in main repo config) and
        // clear the index stat cache with `git read-tree HEAD` so `git status`
        // MUST inspect tracked file bytes: `sync_task_folder` must disable the
        // worktree-local filter during `require_clean_legacy_worktree_for_migration`
        // so the filter command is never invoked.
        run(&legacy_data, &["reset", "--hard", &base_tip]);
        let sentinel = code.parent().unwrap().join("legacy-worktree-filter-ran");
        let _ = std::fs::remove_file(&sentinel);
        let sentinel_posix = sentinel.display().to_string().replace('\\', "/");
        run(&code, &["config", "extensions.worktreeConfig", "true"]);
        run(
            &legacy_data,
            &[
                "config",
                "--worktree",
                "filter.legacyonly.clean",
                &format!("echo ran > '{sentinel_posix}'; exit 1"),
            ],
        );
        let info_attrs = common_dir.join("info").join("attributes");
        std::fs::write(&info_attrs, "*.json filter=legacyonly\n").unwrap();
        run(&legacy_data, &["read-tree", "HEAD"]);
        assert!(!sentinel.exists());
        let migrated = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert!(
            !sentinel.exists(),
            "worktree-local clean filter must never execute during legacy migration cleanliness check"
        );
        // Positive control: clear the index stat cache again and run an
        // unprotected `git status` in the linked legacy checkout to prove the
        // worktree-local clean filter really executes when not neutralized.
        run(&legacy_data, &["read-tree", "HEAD"]);
        let _ = std::process::Command::new("git")
            .current_dir(&legacy_data)
            .args(["status", "--porcelain=v1"])
            .output()
            .unwrap();
        assert!(
            sentinel.exists(),
            "positive control: unprotected git status in legacy checkout must invoke active worktree-local clean filter"
        );
        let _ = std::fs::remove_file(&sentinel);
        let _ = std::fs::remove_file(&info_attrs);
        assert!(migrated.pushed);
        assert!(matches!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "mig-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // Verify first-time migration compares the legacy candidate against
        // SQLite's recorded committed basis (not just the fetched remote tip):
        // when the enrolled SQLite basis holds the permanent tombstone for
        // `mig-tomb-key` while the remote branch is deleted/absent, a legacy
        // successor that drops `mig-tomb-key`'s tombstone MUST be refused
        // BEFORE creating `sync_ref`!
        let enrolled_tomb_tip = migrated.local_head.clone();
        let mut dropped_tomb_paths = std::collections::BTreeMap::new();
        dropped_tomb_paths.insert("memories/mig-tomb-key/head.json".to_owned(), None);
        let dropped_tomb_tip = commit_fixture_paths(
            &code,
            &common_dir,
            &enrolled_tomb_tip,
            &[enrolled_tomb_tip.as_str()],
            "legacy successor dropping permanent tombstone",
            &dropped_tomb_paths,
        );
        // Delete the remote branch on `origin` so the refusal below can ONLY
        // come from comparing `dropped_tomb_tip` against SQLite's recorded
        // committed basis (not from `fetch_and_check_memory_revisions`).
        run(&remote, &["update-ref", "-d", "refs/heads/engram-data"]);
        run(&legacy_data, &["reset", "--hard", &dropped_tomb_tip]);
        run(&code, &["update-ref", "-d", "refs/engram/data/engram-data"]);
        let dropped_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let dropped_text = format!("{dropped_err:#}");
        assert!(
            dropped_text.contains("drops memory keys") && dropped_text.contains("mig-tomb-key"),
            "first-time migration must refuse legacy commit that drops a recorded tombstone even when remote branch is absent, got: {dropped_text}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&code, "refs/engram/data/engram-data"))
                .unwrap()
                .is_none(),
            "sync_ref must not be created when first-time migration drops a recorded tombstone"
        );

        // Verify pending `FolderWrite` journal handling during first-time
        // migration: a committed legacy export whose postimages were tampered
        // with (even though `HEAD^ == pending.parent`) MUST be refused before
        // creating `sync_ref`, and a cleanly committed legacy export MUST be
        // confirmed atomically AND consume its `FolderWrite` journal!
        let (exchange2, marker2, _, seed2) = setup_sync_exchange_with_head(2);
        let code2 = exchange2.code().to_path_buf();
        let legacy_data2 = exchange2.checkout.clone();
        let project_id2 = exchange2.tree.project.project_id.clone();
        let ids2 = exchange2.ids();
        let mut push_opts2 = sync_options();
        push_opts2.no_push = false;
        exchange2
            .a
            .rename(&ids2[..1], "Pending legacy journal task");
        let legacy_wt2 =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        let _ = exchange2
            .a
            .service
            .export_task_sync_data_folder(
                &legacy_wt2,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        let exported_task_path = legacy_data2
            .join(".engram")
            .join("tasks")
            .join(format!("{}.json", ids2[0].0));
        let exact_exported_bytes = std::fs::read(&exported_task_path).unwrap();
        let mut tampered_doc: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&exact_exported_bytes).unwrap();
        tampered_doc.title = "Tampered after legacy export".into();
        std::fs::write(
            &exported_task_path,
            crate::task_sync::pretty(&tampered_doc).unwrap(),
        )
        .unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "tampered pending export",
            ],
        );
        let tampered_err = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{tampered_err:#}").contains("cannot confirm the exact export"),
            "first-time migration must refuse tampered pending FolderWrite export even when parent matches, got: {tampered_err:#}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&code2, "refs/engram/data/engram-data"))
                .unwrap()
                .is_none(),
            "sync_ref must not be created for a tampered pending FolderWrite export"
        );

        // Restore the exact exported bytes on the commit rooted at `seed2`,
        // AND first test post-CAS SQLite rollback on first-time migration
        // (`sync_ref` created while SQLite rolls back to `Written`): retry MUST
        // confirm the export in SQLite, consume the `FolderWrite` journal,
        // remove the marker, and push!
        std::fs::write(&exported_task_path, &exact_exported_bytes).unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--amend",
                "--no-gpg-sign",
                "-qm",
                "exact pending export",
            ],
        );
        assert_eq!(git_text(&legacy_data2, &["rev-parse", "HEAD^"]), seed2);
        let exact_export_tip = git_text(&legacy_data2, &["rev-parse", "HEAD"]);
        crate::work_service::task_sync_conflict::AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT
            .with(|slot| {
                slot.set(Some(Box::new(|| {
                    anyhow::bail!("simulated post-CAS rollback during migration")
                })));
            });
        let rolled_back = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{rolled_back:#}").contains("simulated post-CAS rollback during migration"),
            "expected simulated post-CAS rollback, got: {rolled_back:#}"
        );
        assert_eq!(
            git_text(&code2, &["rev-parse", "refs/engram/data/engram-data"]),
            exact_export_tip
        );
        let common_dir2 = code2.join(".git");
        let owner_after = exchange2.a.service.folder_write_owner().unwrap();
        assert!(
            load_legacy_journal_marker(&common_dir2, &project_id2, "engram-data")
                .unwrap()
                .is_some(),
            "durable legacy-journal marker must persist after post-CAS SQLite rollback"
        );
        let confirmed_after_rollback = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap();
        assert!(confirmed_after_rollback.pushed);
        assert_eq!(confirmed_after_rollback.local_head, exact_export_tip);
        assert!(
            directory::FolderWrite::pending(&legacy_wt2, Some(&owner_after))
                .unwrap()
                .is_none(),
            "post-rollback settled-ref retry must consume the FolderWrite journal"
        );
        assert!(
            load_legacy_journal_marker(&common_dir2, &project_id2, "engram-data")
                .unwrap()
                .is_none(),
            "durable legacy-journal marker must be removed after post-rollback recovery"
        );

        // Next exercise legacy-descendant adoption:
        // (1) Post-CAS SQLite rollback on adoption -> retry confirms in SQLite,
        //     consumes journal, and removes marker.
        exchange2
            .a
            .rename(&ids2[..1], "Adopted legacy journal task 1");
        let legacy_wt_adopt1 =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        let _ = exchange2
            .a
            .service
            .export_task_sync_data_folder(
                &legacy_wt_adopt1,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "adopted legacy export 1",
            ],
        );
        let adopt_tip1 = git_text(&legacy_data2, &["rev-parse", "HEAD"]);
        crate::work_service::task_sync_conflict::AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT
            .with(|slot| {
                slot.set(Some(Box::new(|| {
                    anyhow::bail!("simulated post-CAS rollback during adoption")
                })));
            });
        let adopt_rollback = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{adopt_rollback:#}").contains("simulated post-CAS rollback during adoption")
        );
        assert_eq!(
            git_text(&code2, &["rev-parse", "refs/engram/data/engram-data"]),
            adopt_tip1
        );
        // Commit a clean Git-only successor directly on the attached legacy
        // branch while the original `FolderWrite` journal is still pending
        // after SQLite rolled back -> settled-ref recovery MUST prove the
        // original export directly against `adopt_tip1`, confirm SQLite, clear
        // the original journal, and then adopt the Git-only successor cleanly!
        let mut git_only_doc = read_task_doc(&code2, &adopt_tip1, ids2[0]);
        git_only_doc.title = "Git-only successor after rollback".into();
        std::fs::write(
            &exported_task_path,
            crate::task_sync::pretty(&git_only_doc).unwrap(),
        )
        .unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "git-only successor after rollback",
            ],
        );
        let git_successor_tip = git_text(&legacy_data2, &["rev-parse", "HEAD"]);
        let adopted1 = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap();
        assert!(adopted1.pushed);
        assert_eq!(adopted1.local_head, git_successor_tip);
        assert!(
            directory::FolderWrite::pending(&legacy_wt2, Some(&owner_after))
                .unwrap()
                .is_none()
        );

        // (2) Post-commit crash BEFORE `recovery.finish` on adoption, FOLLOWED
        //     by a manual export replacing the displaced journal and committing
        //     a clean successor -> settled-ref recovery MUST preserve the
        //     replacement journal (by matching `recorded_head_id`) so normal
        //     descendant adoption confirms, pushes, and consumes the successor!
        exchange2
            .a
            .rename(&ids2[..1], "Adopted legacy journal task 2");
        let legacy_wt_adopt2 =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        let _ = exchange2
            .a
            .service
            .export_task_sync_data_folder(
                &legacy_wt_adopt2,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "adopted legacy export 2",
            ],
        );
        let adopt_tip2 = git_text(&legacy_data2, &["rev-parse", "HEAD"]);
        crate::work_service::task_sync_conflict::AFTER_LEGACY_MIGRATION_COMMIT_BEFORE_JOURNAL_FINISH
            .with(|slot| {
                slot.set(Some(Box::new(|| {
                    anyhow::bail!("simulated crash before legacy journal finish")
                })));
            });
        let crashed = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap_err();
        assert!(format!("{crashed:#}").contains("simulated crash before legacy journal finish"));
        assert_eq!(
            git_text(&code2, &["rev-parse", "refs/engram/data/engram-data"]),
            adopt_tip2
        );
        assert!(
            load_legacy_journal_marker(&common_dir2, &project_id2, "engram-data")
                .unwrap()
                .is_some()
        );

        // Before retrying sync, perform a manual export + commit a clean
        // successor that displaces the leftover journal in the same slot.
        exchange2
            .a
            .rename(&ids2[..1], "Replacement manual export task 3");
        let legacy_wt_adopt3 =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        let _ = exchange2
            .a
            .service
            .export_task_sync_data_folder(
                &legacy_wt_adopt3,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        run(&legacy_data2, &["add", "-A"]);
        run(
            &legacy_data2,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "replacement manual export 3",
            ],
        );
        let adopt_tip3 = git_text(&legacy_data2, &["rev-parse", "HEAD"]);

        let adopted3 = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap();
        assert!(adopted3.pushed);
        assert_eq!(adopted3.local_head, adopt_tip3);
        assert!(
            directory::FolderWrite::pending(&legacy_wt2, Some(&owner_after))
                .unwrap()
                .is_none(),
            "replacement manual export journal must be confirmed and consumed by descendant adoption"
        );
        assert!(
            load_legacy_journal_marker(&common_dir2, &project_id2, "engram-data")
                .unwrap()
                .is_none(),
            "durable legacy-journal recovery marker must be removed after recovery"
        );

        // (3) A settled legacy-journal recovery marker belonging to ANOTHER
        //     local store must NEVER be unlinked by a foreign store's sync;
        //     instead sync refuses cleanly and leaves the foreign marker intact!
        let foreign_owner = crate::ObjectId::mint();
        save_legacy_journal_marker_atomic(
            &common_dir2,
            &project_id2,
            "engram-data",
            &adopt_tip3,
            false,
            false,
            foreign_owner.clone(),
            crate::ObjectId::mint(),
            None,
        )
        .unwrap();
        let foreign_err = sync_runtime()
            .block_on(
                exchange2
                    .a
                    .service
                    .sync_task_folder(&marker2, &push_opts2, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{foreign_err:#}").contains("unfinished legacy task-sync journal recovery"),
            "expected foreign-owner settled recovery refusal, got: {foreign_err:#}"
        );
        let kept_marker = load_legacy_journal_marker(&common_dir2, &project_id2, "engram-data")
            .unwrap()
            .expect("foreign owner's legacy-journal marker must remain intact on disk");
        assert_eq!(kept_marker.journal_owner, foreign_owner);
        remove_legacy_journal_marker(&common_dir2, &project_id2, "engram-data").unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sync_conflict_resolve_reconciles_competing_tombstones_by_adopting_incoming() {
        use sha2::Digest as _;

        let (exchange, marker, remote, mem_base) = setup_memory_sync_exchange();
        let code = exchange.code().to_path_buf();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();
        let peer_b =
            open_seeded_peer_service(code.parent().unwrap(), &project_id, "peer-b-losing-parent");
        let peer_c =
            open_seeded_peer_service(code.parent().unwrap(), &project_id, "peer-c-losing-parent");
        let peer_d = open_seeded_peer_service(
            code.parent().unwrap(),
            &project_id,
            "peer-d-unrelated-merge",
        );

        // 1. Seed `reconcile-tomb-key` active on both local and remote.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;

        let rev_id = crate::ObjectId::mint();
        let body = "Active memory before independent peer and local forget";
        let body_sha256 = format!("{:x}", sha2::Sha256::digest(body.as_bytes()));
        let rev = crate::task_sync::memories::Revision {
            provenance: crate::task_sync::memories::ImportProvenance {
                format: crate::task_sync::memories::FORMAT.to_owned(),
                project_id: project_id.clone(),
                key: "reconcile-tomb-key".to_owned(),
                revision_id: rev_id.clone(),
                previous: None,
                body_sha256,
                retiring_target: None,
                source_clear: false,
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/base".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "seed active key".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
            body: body.to_owned(),
        };
        let active_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "reconcile-tomb-key",
            "head": crate::task_sync::memories::Head::Active {
                chain: vec![rev_id.clone()],
            },
        });
        let active_head_bytes = serde_json::to_vec_pretty(&active_head).unwrap();
        let active_rev_bytes = serde_json::to_vec_pretty(&rev).unwrap();
        let mut base_paths = std::collections::BTreeMap::new();
        base_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(active_head_bytes.clone()),
        );
        base_paths.insert(
            format!("memories/reconcile-tomb-key/{rev_id}.json"),
            Some(active_rev_bytes.clone()),
        );
        let base_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &mem_base,
            &[mem_base.as_str()],
            "publish reconcile-tomb-key active",
            &base_paths,
        );
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(synced.local_head, base_tip);

        // 2. Local forgets `reconcile-tomb-key` and exports to `sync_ref`
        // without pushing (`--no-push`), modeling a post-commit push race.
        exchange
            .a
            .service
            .forget_project_memory("reconcile-tomb-key".into(), Utc::now())
            .unwrap();
        let mut no_push_opts = sync_options();
        no_push_opts.include_memories = true;
        no_push_opts.no_push = true;
        let local_tomb_tip = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &no_push_opts, |_| {}),
            )
            .unwrap()
            .local_head;
        assert_ne!(local_tomb_tip, base_tip);
        let local_head_bytes = git_text(
            &code,
            &[
                "show",
                &format!("{local_tomb_tip}:.engram/memories/reconcile-tomb-key/head.json"),
            ],
        )
        .into_bytes();
        let _ = serde_json::from_slice::<serde_json::Value>(&local_head_bytes).unwrap();

        // 3. Peer pushes a DIFFERENT tombstone for `reconcile-tomb-key` to `origin`.
        let remote_tomb = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "reconcile-tomb-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/remote".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "peer competing tombstone".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let remote_head_bytes = serde_json::to_vec_pretty(&remote_tomb).unwrap();
        let mut remote_tomb_paths = std::collections::BTreeMap::new();
        remote_tomb_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_head_bytes.clone()),
        );
        remote_tomb_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let remote_tomb_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "peer competing tombstone",
            &remote_tomb_paths,
        );

        // 4. Ordinary sync opens an isolated conflict between the two differing tombstones.
        let open_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap_err();
        let conflict = open_err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| {
                panic!("expected isolated conflict for competing tombstones, got: {open_err:#}")
            });
        assert_eq!(conflict.local_parent(), local_tomb_tip);
        assert_eq!(conflict.incoming_parent(), remote_tomb_tip);
        let tomb_dir = conflict
            .conflict_worktree()
            .join(".engram/memories/reconcile-tomb-key");

        let mut resolve_opts = sync_options();
        resolve_opts.include_memories = true;
        resolve_opts.no_push = false;
        resolve_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());

        // 4a. Keeping local's tombstone MUST be rejected against `incoming_parent`!
        std::fs::write(tomb_dir.join("head.json"), &local_head_bytes).unwrap();
        let keep_local_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{keep_local_err:#}").contains("changes the permanent retirement"),
            "keeping local tombstone must refuse against incoming parent, got: {keep_local_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_tomb_tip
        );

        // 4b. Forging a third tombstone MUST be rejected!
        let forged_tomb = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "reconcile-tomb-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "forged/third".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "forged third tombstone".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let forged_head_bytes = serde_json::to_vec_pretty(&forged_tomb).unwrap();
        std::fs::write(tomb_dir.join("head.json"), &forged_head_bytes).unwrap();
        let forged_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{forged_err:#}").contains("changes the permanent retirement"),
            "forged third tombstone must refuse, got: {forged_err:#}"
        );

        // 4c. Resurrecting the key back to Active MUST be rejected!
        std::fs::write(tomb_dir.join("head.json"), &active_head_bytes).unwrap();
        std::fs::write(tomb_dir.join(format!("{rev_id}.json")), &active_rev_bytes).unwrap();
        let resurrect_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{resurrect_err:#}").contains("changes the permanent retirement"),
            "resurrecting retired memory must refuse, got: {resurrect_err:#}"
        );
        std::fs::remove_file(tomb_dir.join(format!("{rev_id}.json"))).unwrap();

        // 4d. Direct helper check: `memory_merge_local_parent_retirements` MUST
        // also refuse replacing `local_tomb_tip`'s tombstone with a forged
        // tombstone when `incoming_parent` is still `Active` (`base_tip`).
        let mut forged_paths = std::collections::BTreeMap::new();
        forged_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        );
        forged_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let forged_commit = commit_fixture_paths(
            &code,
            &common_dir,
            &local_tomb_tip,
            &[local_tomb_tip.as_str(), base_tip.as_str()],
            "forged tombstone against active incoming parent",
            &forged_paths,
        );
        let forged_vs_active = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &base_tip,
            &forged_commit,
        )
        .unwrap_err();
        assert!(
            format!("{forged_vs_active:#}").contains("changes the permanent retirement"),
            "replacing local tombstone when incoming parent is active must refuse, got: {forged_vs_active:#}"
        );

        // 5. Adopting `incoming_parent`'s exact tombstone reconciles cleanly,
        // publishes the 2-parent merge commit, imports into SQLite, and pushes!
        std::fs::write(tomb_dir.join("head.json"), &remote_head_bytes).unwrap();
        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert!(resolved.pushed);
        let parents = git_text(&code, &["show", "-s", "--format=%P", &resolved.local_head]);
        assert_eq!(parents, format!("{local_tomb_tip} {remote_tomb_tip}"));
        let published_head_bytes = git_text(
            &code,
            &[
                "show",
                &format!(
                    "{}:.engram/memories/reconcile-tomb-key/head.json",
                    resolved.local_head
                ),
            ],
        )
        .into_bytes();
        assert_eq!(published_head_bytes, remote_head_bytes);
        let read_session = crate::SessionId("reader-session".into());
        let read_actor = crate::ActorContext {
            actor_id: "reader".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(read_session.clone()),
            source_tool: None,
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "verify memory state".into(),
        };
        assert!(matches!(
            exchange
                .a
                .service
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "reconcile-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 6a. Another enrolled checkout sitting at the losing tombstone parent
        // `local_tomb_tip` MUST be able to fast-forward onto the resolved merge
        // commit `resolved.local_head` cleanly!
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/engram-data",
                &local_tomb_tip,
            ],
        );
        let _ = peer_b
            .import_sync_commit(
                &code,
                "refs/engram/data/engram-data",
                &local_tomb_tip,
                true,
                &mut SyncProgress::new(|_: &ImportOutcome| {}),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let ff_merge = sync_runtime()
            .block_on(peer_b.sync_task_folder(&marker, &mem_opts, |_| {}))
            .unwrap();
        assert_eq!(ff_merge.local_head, resolved.local_head);
        assert!(matches!(
            peer_b
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "reconcile-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 6b. Export a normal descendant commit `descendant_tip` on top of the
        // resolved merge and verify a third enrolled checkout sitting at the
        // losing parent `local_tomb_tip` ALSO fast-forwards cleanly onto the
        // descendant!
        let ids = exchange.ids();
        exchange
            .a
            .rename(&ids[..1], "Descendant task edit after tombstone merge");
        let descendant = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap();
        assert!(descendant.pushed);
        assert_ne!(descendant.local_head, resolved.local_head);

        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/engram-data",
                &local_tomb_tip,
            ],
        );
        let _ = peer_c
            .import_sync_commit(
                &code,
                "refs/engram/data/engram-data",
                &local_tomb_tip,
                true,
                &mut SyncProgress::new(|_: &ImportOutcome| {}),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let ff_descendant = sync_runtime()
            .block_on(peer_c.sync_task_folder(&marker, &mem_opts, |_| {}))
            .unwrap();
        assert_eq!(ff_descendant.local_head, descendant.local_head);
        assert!(matches!(
            peer_c
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "reconcile-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 6c. Configure hostile `log.*` repo settings (`log.diffMerges=combined`,
        // `log.follow=true`, `log.showRoot=false`) to prove history verification
        // isolates its log flags (`--diff-merges=separate`, `log.follow=false`,
        // `log.showRoot=true`/`--root`). Build a second branch off
        // `resolved.local_head` carrying the resolved tombstone unchanged and
        // merge both branches in an unrelated 2-parent task merge
        // `unrelated_merge`. Verify a losing-parent peer at `local_tomb_tip`
        // fast-forwards cleanly onto `unrelated_merge`.
        {
            use std::io::Write as _;
            let mut config = std::fs::OpenOptions::new()
                .append(true)
                .open(common_dir.join("config"))
                .unwrap();
            writeln!(
                config,
                "\n[log]\n\tdiffMerges = combined\n\tfollow = true\n\tshowRoot = false"
            )
            .unwrap();
        }
        let mut right_task = exchange.tree.tasks[1].clone();
        right_task.title = "Sibling branch edit after tombstone merge".into();
        let right_task_bytes = crate::task_sync::pretty(&right_task).unwrap();
        let mut right_paths = std::collections::BTreeMap::new();
        right_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(right_task_bytes.clone()),
        );
        let mut merged_unrelated_paths = std::collections::BTreeMap::new();
        merged_unrelated_paths.insert(format!("tasks/{}.json", ids[1].0), Some(right_task_bytes));
        let mut batch_6c = FixtureBatch::new();
        let desc_right_mark = batch_6c.commit(
            &resolved.local_head,
            &[resolved.local_head.as_str()],
            "sibling task edit after tombstone merge",
            &right_paths,
        );
        batch_6c.commit_at_ref(
            "refs/heads/engram-data",
            &descendant.local_head,
            &[descendant.local_head.as_str(), desc_right_mark.as_str()],
            "unrelated task merge after tombstone resolution",
            &merged_unrelated_paths,
        );
        let unrelated_merge = batch_6c.finish(&remote, Some(&remote)).pop().unwrap();
        run(
            &code,
            &[
                "update-ref",
                "refs/engram/data/engram-data",
                &local_tomb_tip,
            ],
        );
        let _ = peer_d
            .import_sync_commit(
                &code,
                "refs/engram/data/engram-data",
                &local_tomb_tip,
                true,
                &mut SyncProgress::new(|_: &ImportOutcome| {}),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let ff_unrelated_merge = sync_runtime()
            .block_on(peer_d.sync_task_folder(&marker, &mem_opts, |_| {}))
            .unwrap();
        assert_eq!(ff_unrelated_merge.local_head, unrelated_merge);
        assert!(matches!(
            peer_d
                .read_store_at(Utc::now())
                .unwrap()
                .project_memory_full(
                    &project_id,
                    &read_session,
                    &read_actor,
                    "reconcile-tomb-key",
                    None,
                ),
            Err(crate::storage::StoreError::ProjectMemoryRetired(_))
        ));

        // 6d. Later legitimate merge whose older-lineage parent still holds
        // `local_head_bytes` (`losing_peer_edit`, child of `local_tomb_tip`)
        // while the other parent is `descendant.local_head` (carrying
        // `remote_head_bytes`): verify BOTH merge publication
        // (`memory_merge_local_parent_retirements`) and losing-peer fast-forward
        // (`memory_fast_forward_retirements` from `local_tomb_tip`) succeed!
        let mut losing_peer_task = exchange.tree.tasks[1].clone();
        losing_peer_task.title = "Unpushed task edit on losing tombstone lineage".into();
        let losing_peer_bytes = crate::task_sync::pretty(&losing_peer_task).unwrap();
        let mut losing_peer_paths = std::collections::BTreeMap::new();
        losing_peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(losing_peer_bytes.clone()),
        );
        let losing_peer_edit = commit_fixture_paths(
            &code,
            &common_dir,
            &local_tomb_tip,
            &[local_tomb_tip.as_str()],
            "unpushed edit on losing tombstone lineage",
            &losing_peer_paths,
        );
        let mut losing_reconcile_paths = std::collections::BTreeMap::new();
        losing_reconcile_paths.insert(format!("tasks/{}.json", ids[1].0), Some(losing_peer_bytes));
        let losing_reconcile_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&descendant.local_head),
                &losing_reconcile_paths,
            ))
            .unwrap();
        let losing_reconcile_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &losing_reconcile_tree,
                &[losing_peer_edit.as_str(), descendant.local_head.as_str()],
                "reconcile losing-lineage edit with resolved tombstone descendant",
            ))
            .unwrap();
        git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &losing_peer_edit,
            &descendant.local_head,
            &losing_reconcile_merge,
        )
        .unwrap();
        git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &losing_reconcile_merge,
        )
        .unwrap();

        // Build the remaining DAG fixture commits for 6e, 6f, 7a-7i, 7k, and 7f
        // in one `git fast-import` pass instead of 22 multi-process cycles.
        let third_tomb_head = serde_json::json!({
            "format": crate::task_sync::memories::FORMAT,
            "project_id": project_id,
            "key": "reconcile-tomb-key",
            "head": crate::task_sync::memories::Head::Tombstone {
                source: crate::task_sync::memories::Source {
                    actor_id: "peer/third".to_owned(),
                    actor_kind: "human".to_owned(),
                    actor_context: None,
                    reason: "third independent retirement".to_owned(),
                    remembered_at: Utc::now(),
                },
            },
        });
        let third_head_bytes = serde_json::to_vec_pretty(&third_tomb_head).unwrap();
        let local_compact_bytes = serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(&local_head_bytes).unwrap(),
        )
        .unwrap();
        assert_ne!(local_compact_bytes, local_head_bytes);
        let remote_compact_bytes = serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(&remote_head_bytes).unwrap(),
        )
        .unwrap();
        assert_ne!(remote_compact_bytes, remote_head_bytes);

        let mut dag = FixtureBatch::new();
        let third_tomb_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(third_head_bytes.clone()),
            ),
            (format!("memories/reconcile-tomb-key/{rev_id}.json"), None),
        ]);
        let m_third_tomb = dag.commit(
            &base_tip,
            &[base_tip.as_str()],
            "third independent memory retirement off base",
            &third_tomb_paths,
        );
        let second_adoption_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(third_head_bytes.clone()),
        )]);
        let _m_second_adoption = dag.commit(
            &resolved.local_head,
            &[resolved.local_head.as_str(), m_third_tomb.as_str()],
            "second competing tombstone adoption",
            &second_adoption_paths,
        );
        let reformat_local_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_compact_bytes),
        )]);
        let m_reformatted_local = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str()],
            "formatting-only head.json edit on local tombstone",
            &reformat_local_paths,
        );
        let reformat_remote_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_compact_bytes.clone()),
        )]);
        let m_reformatted_remote = dag.commit(
            &remote_tomb_tip,
            &[remote_tomb_tip.as_str()],
            "formatting-only head.json edit on remote tombstone",
            &reformat_remote_paths,
        );
        let reformat_merge_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_compact_bytes),
        )]);
        let _m_reformat_merge = dag.commit(
            &m_reformatted_local,
            &[m_reformatted_local.as_str(), m_reformatted_remote.as_str()],
            "competing tombstone merge after formatting-only edits",
            &reformat_merge_paths,
        );
        let linear_rewrite_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_head_bytes.clone()),
        )]);
        let _m_linear_rewrite = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str()],
            "illegal linear tombstone rewrite",
            &linear_rewrite_paths,
        );
        let forged_merge_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        )]);
        let _m_forged_merge = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str(), remote_tomb_tip.as_str()],
            "forged third tombstone in 2-parent merge",
            &forged_merge_paths,
        );
        let resurrect_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(active_head_bytes.clone()),
            ),
            (
                format!("memories/reconcile-tomb-key/{rev_id}.json"),
                Some(active_rev_bytes.clone()),
            ),
        ]);
        let m_resurrect_merge = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str(), base_tip.as_str()],
            "illegal resurrection merge",
            &resurrect_paths,
        );
        let reretire_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(remote_head_bytes),
            ),
            (format!("memories/reconcile-tomb-key/{rev_id}.json"), None),
        ]);
        let _m_reretire = dag.commit(
            &m_resurrect_merge,
            &[m_resurrect_merge.as_str()],
            "re-retire after resurrection",
            &reretire_paths,
        );
        let rollback_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes.clone()),
        )]);
        let _m_rollback_merge = dag.commit(
            &resolved.local_head,
            &[resolved.local_head.as_str(), local_tomb_tip.as_str()],
            "illegal rollback to strict ancestor tombstone",
            &rollback_paths,
        );
        let mut copy_task = exchange.tree.tasks[1].clone();
        copy_task.title = "Unrelated copy commit off losing tombstone parent".into();
        let copy_paths = std::collections::BTreeMap::from([(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&copy_task).unwrap()),
        )]);
        let m_copy_of_local = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str()],
            "unrelated copy commit off local_tomb_tip",
            &copy_paths,
        );
        let m_copy_rollback_merge = dag.commit(
            &resolved.local_head,
            &[resolved.local_head.as_str(), m_copy_of_local.as_str()],
            "illegal copy-commit rollback to earlier tombstone",
            &rollback_paths,
        );
        let after_rollback_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(third_head_bytes),
        )]);
        let _m_after_rollback = dag.commit(
            &m_copy_rollback_merge,
            &[m_copy_rollback_merge.as_str(), m_third_tomb.as_str()],
            "adopt third tombstone after intermediate rollback",
            &after_rollback_paths,
        );
        let replay_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(local_head_bytes.clone()),
            ),
            (format!("memories/reconcile-tomb-key/{rev_id}.json"), None),
        ]);
        let m_replay_off_base = dag.commit(
            &base_tip,
            &[base_tip.as_str()],
            "replay earlier local tombstone off active base",
            &replay_paths,
        );
        let m_replay_merge = dag.commit(
            &resolved.local_head,
            &[resolved.local_head.as_str(), m_replay_off_base.as_str()],
            "merge replayed earlier tombstone off active base",
            &rollback_paths,
        );
        let _m_outer_nested = dag.commit(
            &m_third_tomb,
            &[m_third_tomb.as_str(), m_replay_merge.as_str()],
            "outer merge adopting nested adopted-side replay rollback",
            &rollback_paths,
        );
        let mut active_side_task = exchange.tree.tasks[1].clone();
        active_side_task.title = "Active sibling off base for octopus resurrection test".into();
        let active_side_paths = std::collections::BTreeMap::from([(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&active_side_task).unwrap()),
        )]);
        let m_active_sibling = dag.commit(
            &base_tip,
            &[base_tip.as_str()],
            "active sibling for octopus test",
            &active_side_paths,
        );
        let octo_resurrect_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(active_head_bytes),
            ),
            (
                format!("memories/reconcile-tomb-key/{rev_id}.json"),
                Some(active_rev_bytes),
            ),
        ]);
        let m_octopus_resurrect = dag.commit(
            &remote_tomb_tip,
            &[
                remote_tomb_tip.as_str(),
                base_tip.as_str(),
                m_active_sibling.as_str(),
            ],
            "3-parent octopus merge resurrecting tombstoned memory",
            &octo_resurrect_paths,
        );
        let octo_reretire_paths = std::collections::BTreeMap::from([
            (
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(forged_head_bytes.clone()),
            ),
            (format!("memories/reconcile-tomb-key/{rev_id}.json"), None),
        ]);
        let m_after_octopus_retire = dag.commit(
            &m_octopus_resurrect,
            &[m_octopus_resurrect.as_str()],
            "re-retire after octopus resurrection",
            &octo_reretire_paths,
        );
        let _m_outer_octo = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str(), m_after_octopus_retire.as_str()],
            "outer merge adopting post-octopus re-retirement",
            &octo_reretire_paths,
        );
        let side_forged_paths = std::collections::BTreeMap::from([(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        )]);
        let m_side_forged = dag.commit(
            &remote_tomb_tip,
            &[remote_tomb_tip.as_str()],
            "side-branch single-parent tombstone rewrite",
            &side_forged_paths,
        );
        let _m_side_forged_merge = dag.commit(
            &local_tomb_tip,
            &[local_tomb_tip.as_str(), m_side_forged.as_str()],
            "merge adopting side-branch forged tombstone",
            &side_forged_paths,
        );
        let dag_oids = dag.finish(&code, Some(&common_dir));
        let third_tomb_tip = &dag_oids[0];
        let second_adoption_merge = &dag_oids[1];
        let reformatted_local = &dag_oids[2];
        let reformatted_remote = &dag_oids[3];
        let reformat_merge = &dag_oids[4];
        let linear_rewrite_commit = &dag_oids[5];
        let forged_merge_commit = &dag_oids[6];
        let reretire_commit = &dag_oids[8];
        let rollback_merge = &dag_oids[9];
        let copy_of_local = &dag_oids[10];
        let copy_rollback_merge = &dag_oids[11];
        let after_rollback_merge = &dag_oids[12];
        let replay_off_base = &dag_oids[13];
        let replay_merge = &dag_oids[14];
        let outer_nested_merge = &dag_oids[15];
        let after_octopus_retire = &dag_oids[18];
        let outer_octo_merge = &dag_oids[19];
        let side_forged = &dag_oids[20];
        let side_forged_merge = &dag_oids[21];

        // 6e. Two successive valid competing-tombstone adoptions (`A -> B -> C`).
        git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            third_tomb_tip,
            second_adoption_merge,
        )
        .unwrap();
        git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            second_adoption_merge,
        )
        .unwrap();

        // 6f. Formatting-only single-parent `head.json` edits on either side.
        git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            reformatted_local,
            reformatted_remote,
            reformat_merge,
        )
        .unwrap();
        git::memory_fast_forward_retirements(&code, &project_id, &local_tomb_tip, reformat_merge)
            .unwrap();

        // 7a. Linear 1-parent rewrite of `local_tomb_tip` to `remote_head_bytes`.
        let linear_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            linear_rewrite_commit,
        )
        .unwrap_err();
        assert!(
            format!("{linear_err:#}").contains("changes the permanent retirement"),
            "linear 1-parent tombstone rewrite must refuse, got: {linear_err:#}"
        );

        // 7b. 2-parent merge forging a third tombstone not on either parent.
        let forged_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            forged_merge_commit,
        )
        .unwrap_err();
        assert!(
            format!("{forged_ff_err:#}").contains("changes the permanent retirement"),
            "forged third tombstone in merge must refuse fast-forward, got: {forged_ff_err:#}"
        );

        // 7c. 2-parent merge resurrecting to Active followed by re-retirement.
        let resurrect_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            reretire_commit,
        )
        .unwrap_err();
        assert!(
            format!("{resurrect_ff_err:#}").contains("changes the permanent retirement"),
            "resurrection followed by re-retirement must refuse fast-forward, got: {resurrect_ff_err:#}"
        );

        // 7d. 2-parent merge rolling `resolved.local_head` back to strict ancestor.
        let rollback_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{rollback_ff_err:#}").contains("changes the permanent retirement"),
            "rolling tombstone back to strict ancestor must refuse fast-forward, got: {rollback_ff_err:#}"
        );

        // 7e. Copy-commit rollback bypass.
        let copy_rollback_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            copy_rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{copy_rollback_err:#}").contains("changes the permanent retirement"),
            "copy-commit rollback to earlier tombstone must refuse fast-forward, got: {copy_rollback_err:#}"
        );
        let copy_rollback_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            copy_of_local,
            copy_rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{copy_rollback_merge_err:#}").contains("changes the permanent retirement"),
            "copy-commit rollback must also refuse at merge publication time, got: {copy_rollback_merge_err:#}"
        );

        // 7g. Intermediate rollback between two older-lineage parents.
        let intermediate_rollback_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            after_rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{intermediate_rollback_err:#}").contains("changes the permanent retirement"),
            "intermediate rollback between two older-lineage parents must refuse fast-forward, got: {intermediate_rollback_err:#}"
        );

        // 7h. Replaying byte-identical earlier tombstone off Active base.
        let replay_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            replay_off_base,
            replay_merge,
        )
        .unwrap_err();
        assert!(
            format!("{replay_merge_err:#}").contains("changes the permanent retirement"),
            "replaying earlier tombstone off active base must refuse at merge time, got: {replay_merge_err:#}"
        );
        let replay_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            replay_merge,
        )
        .unwrap_err();
        assert!(
            format!("{replay_ff_err:#}").contains("changes the permanent retirement"),
            "replaying earlier tombstone off active base must refuse at fast-forward, got: {replay_ff_err:#}"
        );

        // 7i. Nested adopted-side rollback via replay off Active base.
        let nested_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            third_tomb_tip,
            replay_merge,
            outer_nested_merge,
        )
        .unwrap_err();
        assert!(
            format!("{nested_merge_err:#}").contains("changes the permanent retirement"),
            "nested adopted-side replay rollback must refuse at merge time, got: {nested_merge_err:#}"
        );
        let nested_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            third_tomb_tip,
            outer_nested_merge,
        )
        .unwrap_err();
        assert!(
            format!("{nested_ff_err:#}").contains("changes the permanent retirement"),
            "nested adopted-side replay rollback must refuse at fast-forward, got: {nested_ff_err:#}"
        );

        // 7j. Root-introduced tombstone on the adopted side MUST be refused even
        // while `log.showRoot=false` is configured in the repository (proving
        // `-c log.showRoot=true --root` includes root diffs and the `_` arm
        // rejects root commits introducing a tombstone).
        let mut root_tomb_paths = std::collections::BTreeMap::new();
        root_tomb_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes),
        );
        root_tomb_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let root_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &root_tomb_paths,
            ))
            .unwrap();
        let root_tomb_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &root_tomb_tree,
                &[],
                "orphan root commit introducing tombstone",
            ))
            .unwrap();
        let side_with_root = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &root_tomb_tree,
                &[base_tip.as_str(), root_tomb_commit.as_str()],
                "adopted side merging orphan root tombstone",
            ))
            .unwrap();
        let outer_root_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &root_tomb_tree,
                &[local_tomb_tip.as_str(), side_with_root.as_str()],
                "outer merge adopting root-introduced tombstone",
            ))
            .unwrap();
        let root_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &side_with_root,
            &outer_root_merge,
        )
        .unwrap_err();
        assert!(
            format!("{root_merge_err:#}").contains("changes the permanent retirement"),
            "root-introduced tombstone must refuse at merge time under log.showRoot=false, got: {root_merge_err:#}"
        );
        let root_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &outer_root_merge,
        )
        .unwrap_err();
        assert!(
            format!("{root_ff_err:#}").contains("changes the permanent retirement"),
            "root-introduced tombstone must refuse at fast-forward under log.showRoot=false, got: {root_ff_err:#}"
        );

        // 7k. Adopted-side 3-parent octopus merge resurrecting a tombstoned
        // parent to Active followed by re-retirement.
        let octo_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            after_octopus_retire,
            outer_octo_merge,
        )
        .unwrap_err();
        assert!(
            format!("{octo_merge_err:#}").contains("changes the permanent retirement"),
            "adopted-side octopus resurrection must refuse at merge time, got: {octo_merge_err:#}"
        );
        let octo_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            outer_octo_merge,
        )
        .unwrap_err();
        assert!(
            format!("{octo_ff_err:#}").contains("changes the permanent retirement"),
            "adopted-side octopus resurrection must refuse at fast-forward, got: {octo_ff_err:#}"
        );

        // 7f. Side-branch forged-tombstone bypass.
        let side_forged_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            side_forged_merge,
        )
        .unwrap_err();
        assert!(
            format!("{side_forged_err:#}").contains("changes the permanent retirement"),
            "merge adopting side-branch forged tombstone must refuse fast-forward, got: {side_forged_err:#}"
        );
        let side_forged_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            side_forged,
            side_forged_merge,
        )
        .unwrap_err();
        assert!(
            format!("{side_forged_merge_err:#}").contains("changes the permanent retirement"),
            "merge adopting side-branch forged tombstone must also refuse at merge publication time, got: {side_forged_merge_err:#}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sync_two_store_legacy_marker_and_export_intent_ownership() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.code().to_path_buf();
        let legacy_data = exchange.checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();
        let ids = exchange.ids();
        let initial_legacy_wt =
            DataWorktree::observe_project(&marker, &project_id, "engram-data").unwrap();
        let store_b = open_peer_service(
            code.parent().unwrap(),
            &project_id,
            "store-b",
            &initial_legacy_wt,
        );
        let owner_a = exchange.a.service.folder_write_owner().unwrap();
        let owner_b = store_b.folder_write_owner().unwrap();
        assert_ne!(owner_a, owner_b);

        // Part 1 (two-store legacy journal marker transitions & containment):
        // Store A performs a manual legacy export and commits `legacy_c1` while
        // its `FolderWrite` journal is still pending, then writes its recovery
        // marker and stops BEFORE CAS (so `refs/engram/data/engram-data` does
        // not exist yet).
        exchange.a.rename(&ids[..1], "Store A legacy export C1");
        let legacy_wt = DataWorktree::observe_project(&marker, &project_id, "engram-data").unwrap();
        let _ = exchange
            .a
            .service
            .export_task_sync_data_folder(
                &legacy_wt,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                false,
                None,
                Utc::now(),
            )
            .unwrap();
        run(&legacy_data, &["add", "-A"]);
        run(
            &legacy_data,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "Store A legacy export C1",
            ],
        );
        let legacy_c1 = git_text(&legacy_data, &["rev-parse", "HEAD"]);
        let pending_a = directory::FolderWrite::pending(&legacy_wt, Some(&owner_a))
            .unwrap()
            .expect("Store A pending FolderWrite journal must exist");
        let recorded_head_a = exchange
            .a
            .service
            .task_sync_folder_head(
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap()
            .0;
        save_legacy_journal_marker_atomic(
            &common_dir,
            &project_id,
            "engram-data",
            &legacy_c1,
            false,
            false,
            owner_a.clone(),
            recorded_head_a,
            pending_a.parent,
        )
        .unwrap();

        let mut push_opts = sync_options();
        push_opts.no_push = false;

        // 1a. Store B attempts to migrate while Store A's unsettled marker is
        // on disk -> MUST refuse before CAS and leave Store A's marker intact!
        let b_blocked_c1 = sync_runtime()
            .block_on(store_b.sync_task_folder(&marker, &push_opts, |_| {}))
            .unwrap_err();
        let b_blocked_c1_text = format!("{b_blocked_c1:#}");
        assert!(
            b_blocked_c1_text.contains("pending legacy task-sync journal marker")
                && b_blocked_c1_text.contains("legacy-journal-"),
            "Store B must refuse to publish through Store A's unsettled marker, got: {b_blocked_c1_text}"
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&code, "refs/engram/data/engram-data"))
                .unwrap()
                .is_none(),
            "Store B must not create sync_ref while blocked by Store A's marker"
        );
        assert_eq!(
            load_legacy_journal_marker(&common_dir, &project_id, "engram-data")
                .unwrap()
                .expect("Store A's marker must remain intact")
                .journal_owner,
            owner_a
        );

        // 1b. Commit a clean Git-only descendant `legacy_c2` on top of
        // `legacy_c1`: Store B MUST STILL refuse because `legacy_c2` contains
        // Store A's unsettled candidate `legacy_c1`!
        let mut c2_doc = read_task_doc(&code, &legacy_c1, ids[1]);
        c2_doc.title = "Git-only descendant C2 on legacy branch".into();
        let task1_path = legacy_data.join(format!(".engram/tasks/{}.json", ids[1].0));
        std::fs::write(&task1_path, crate::task_sync::pretty(&c2_doc).unwrap()).unwrap();
        run(&legacy_data, &["add", "-A"]);
        run(
            &legacy_data,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "Git-only descendant C2",
            ],
        );
        let legacy_c2 = git_text(&legacy_data, &["rev-parse", "HEAD"]);
        let b_blocked_c2 = sync_runtime()
            .block_on(store_b.sync_task_folder(&marker, &push_opts, |_| {}))
            .unwrap_err();
        assert!(
            format!("{b_blocked_c2:#}").contains("pending legacy task-sync journal marker"),
            "Store B must refuse to publish descendant containing Store A's candidate, got: {b_blocked_c2:#}"
        );

        // 1c. Now suppose `refs/engram/data/engram-data` has already settled
        // AND advanced to descendant `legacy_c2` (so `legacy_c1` is a strict
        // ancestor of `sync_ref`):
        // - Store B MUST recognize `legacy_c1` as settled (contained by
        //   `sync_ref`), refuse because `owner_b != owner_a`, and keep Store A's
        //   marker intact.
        // - Store A MUST recognize `legacy_c1` as settled (ancestor of
        //   `sync_ref`), prove & confirm `legacy_c1`, discard Store A's journal,
        //   remove the marker, and complete syncing at `legacy_c2`!
        run(
            &code,
            &["update-ref", "refs/engram/data/engram-data", &legacy_c2],
        );
        let b_settled_err = sync_runtime()
            .block_on(store_b.sync_task_folder(&marker, &push_opts, |_| {}))
            .unwrap_err();
        let b_settled_text = format!("{b_settled_err:#}");
        assert!(
            b_settled_text.contains("unfinished legacy task-sync journal recovery")
                && b_settled_text.contains("legacy-journal-"),
            "Store B must refuse when Store A's candidate is already contained by sync_ref, got: {b_settled_text}"
        );
        assert!(
            load_legacy_journal_marker(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_some(),
            "Store B must never remove Store A's settled legacy marker"
        );

        // 1d. If `MAIN/.engram-data` exists (e.g. removed and recreated) WITHOUT
        // Store A's matching `FolderWrite` journal while Store A's SQLite head
        // is still `Written`, Store A MUST refuse with the exact marker path and
        // RETAIN the shared marker (keeping Store B fenced) instead of silently
        // unlinking it!
        let journal_file = std::fs::read_dir(&legacy_wt.git_directory)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(&owner_a.to_string()))
            })
            .expect("Store A FolderWrite journal file must exist in legacy worktree git dir");
        let saved_journal_bytes = std::fs::read(&journal_file).unwrap();
        std::fs::remove_file(&journal_file).unwrap();
        let missing_journal_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        let missing_journal_text = format!("{missing_journal_err:#}");
        assert!(
            missing_journal_text.contains("no matching pending FolderWrite journal is available")
                && missing_journal_text.contains("legacy-journal-"),
            "Store A must refuse and report marker path when journal is missing for still-Written head, got: {missing_journal_text}"
        );
        assert!(
            load_legacy_journal_marker(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_some(),
            "Store A must retain its marker when SQLite head is still Written and journal is missing"
        );
        // Restore Store A's journal so Store A now completes settled recovery cleanly.
        std::fs::write(&journal_file, &saved_journal_bytes).unwrap();

        let a_recovered = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(a_recovered.pushed);
        assert_eq!(a_recovered.local_head, legacy_c2);
        let legacy_wt_after =
            DataWorktree::observe_project(&marker, &project_id, "engram-data").unwrap();
        assert!(
            directory::FolderWrite::pending(&legacy_wt_after, Some(&owner_a))
                .unwrap()
                .is_none(),
            "Store A's pending FolderWrite journal must be confirmed and discarded"
        );
        assert!(
            load_legacy_journal_marker(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "Store A's recovery marker must be removed once settled recovery finishes"
        );

        // Catch Store B up cleanly to `legacy_c2`.
        let b_synced = sync_runtime()
            .block_on(store_b.sync_task_folder(&marker, &push_opts, |_| {}))
            .unwrap();
        assert_eq!(b_synced.local_head, legacy_c2);

        // Part 2 (two-store ref-only export intent ownership):
        // Store A exports `e1` and stops immediately AFTER CAS via
        // `AFTER_EXPORT_CAS_BEFORE_CONFIRM`.
        exchange.a.rename(&ids[..1], "Store A post-CAS export E1");
        AFTER_EXPORT_CAS_BEFORE_CONFIRM.with(|slot| {
            slot.set(Some(Box::new(|| {
                anyhow::bail!("simulated crash immediately after Store A export CAS")
            })));
        });
        let a_crash = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{a_crash:#}").contains("simulated crash immediately after Store A export CAS")
        );
        let export_e1 = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        assert_ne!(export_e1, legacy_c2);
        let intent_after_crash = load_export_intent(&common_dir, &project_id, "engram-data")
            .unwrap()
            .expect("Store A export intent must persist after post-CAS crash");
        assert_eq!(intent_after_crash.owner, owner_a);
        assert_eq!(intent_after_crash.planned_commit_oid, export_e1);
        let pin_ref = git_text(
            &code,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/engram/exports/",
            ],
        );
        assert!(
            !pin_ref.is_empty(),
            "export planned pin must exist after Store A post-CAS crash"
        );

        // Store B fast-forwards the legacy checkout to `export_e1` and manually
        // imports `export_e1` into Store B's SQLite, then runs `sync_task_folder`:
        // Store B MUST refuse (never treating its own recorded commit as proof
        // of Store A's confirmation!) and MUST leave BOTH the export intent and
        // planned pin intact!
        run(&legacy_data, &["merge", "--ff-only", &export_e1]);
        let legacy_wt_b =
            DataWorktree::observe_project(&marker, &project_id, "engram-data").unwrap();
        let _ = store_b
            .import_sync_folder(&legacy_wt_b, false, &|_| {}, None, None)
            .unwrap();
        let b_intent_err = sync_runtime()
            .block_on(store_b.sync_task_folder(&marker, &push_opts, |_| {}))
            .unwrap_err();
        let b_intent_text = format!("{b_intent_err:#}");
        assert!(
            b_intent_text.contains("unfinished post-CAS export recovery"),
            "Store B must refuse to consume Store A's live export intent, got: {b_intent_text}"
        );
        assert!(
            load_export_intent(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_some(),
            "Store B must leave Store A's export intent intact"
        );
        assert_eq!(
            git_text(
                &code,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/engram/exports/"
                ]
            ),
            pin_ref,
            "Store B must leave Store A's planned export pin intact"
        );

        // Now Store A retries sync -> recovers cleanly from its pre-CAS SQLite
        // head using the preserved intent and pin, confirms `export_e1`, pushes,
        // and cleans up both intent and pin!
        let a_final = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(a_final.pushed);
        assert_eq!(a_final.local_head, export_e1);
        assert!(
            load_export_intent(&common_dir, &project_id, "engram-data")
                .unwrap()
                .is_none(),
            "Store A must remove its export intent after recovery"
        );
        assert!(
            git_text(
                &code,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/engram/exports/"
                ]
            )
            .is_empty(),
            "Store A must unpin its planned export commit after recovery"
        );
    }

    #[test]
    fn sync_ref_export_ignores_concurrent_checkout_and_post_plan_edits_under_same_head() {
        let (exchange, marker, _, base_head) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let legacy_data = exchange.checkout.clone();
        let ids = exchange.ids();
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let legacy_head_before = base_head.clone();

        // 1. Rename task 0 for export. During ref-only staging/commit (after
        //    `plan_sync_ref_export` admitted the exact paths and immediately
        //    before `build_tree_from_admitted_paths` / `commit_tree_in`),
        //    concurrently dirty tracked files AND create a rogue untracked file
        //    in `MAIN/.engram-data` under the SAME HEAD, AND concurrently edit
        //    task 1 in SQLite after the admitted cut.
        exchange.a.rename(&ids[..1], "Admitted task 0 edit");
        let dirty_task_path = legacy_data.join(format!(".engram/tasks/{}.json", ids[1].0));
        let rogue_path = legacy_data.join(".engram/tasks/rogue-concurrent-edit.json");
        let original_task1_bytes = std::fs::read(&dirty_task_path).unwrap();
        let dirty_task_path_hook = dirty_task_path.clone();
        let rogue_path_hook = rogue_path.clone();
        let db_path_hook = exchange.a.database().to_path_buf();
        let task1_id = ids[1];
        crate::work_service::task_sync_conflict::BEFORE_EXPORT_STAGE.with(|slot| {
            slot.set(Some(Box::new(move || {
                std::fs::write(
                    &dirty_task_path_hook,
                    b"{ \"corrupted\": \"checkout edit\" }",
                )?;
                std::fs::write(&rogue_path_hook, b"{ \"rogue\": true }")?;
                // Also apply a concurrent post-plan SQLite edit to task 1.
                let mut store = crate::SqliteStore::open(&db_path_hook)?;
                let current = store.get_work_item(task1_id)?;
                store.revise_work(
                    &crate::ReviseWorkRequest {
                        work_id: task1_id,
                        expected_revision: current.revision,
                        patch: crate::WorkRevisionPatch {
                            title: Some("Post-plan concurrent SQLite edit".into()),
                            ..Default::default()
                        },
                        authority: crate::WorkPlanningAuthority::Project,
                        actor: crate::ActorContext {
                            actor_id: "concurrent-writer".into(),
                            actor_kind: "human".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: None,
                            session_id: Some(crate::SessionId("concurrent-writer".into())),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "concurrent post-plan edit during staging".into(),
                        },
                        idempotency_key: "concurrent-post-plan-task1".into(),
                        updated_at: Utc::now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )?;
                Ok(())
            })));
        });

        let published = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert!(published.pushed);
        assert_ne!(published.local_head, base_head);
        // Verify exact parent is `base_head` and ONLY the admitted export paths
        // (`.engram/project.json` + task 0) changed in the committed tree —
        // neither the concurrent dirty checkout file, the rogue untracked file,
        // nor the post-plan SQLite edit leaked!
        assert_eq!(
            git_text(&code, &["show", "-s", "--format=%P", &published.local_head]),
            base_head
        );
        let changed_paths = git_text(
            &code,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                &base_head,
                &published.local_head,
            ],
        );
        assert_eq!(
            changed_paths,
            format!(".engram/project.json\n.engram/tasks/{}.json", ids[0].0)
        );
        let committed_tree_paths = git_text(
            &code,
            &["ls-tree", "-r", "--name-only", &published.local_head],
        );
        assert!(
            !committed_tree_paths.contains("rogue-concurrent-edit.json"),
            "untracked checkout file must not enter committed tree: {committed_tree_paths}"
        );
        assert!(
            read_task_doc(&code, &published.local_head, ids[0])
                .title
                .contains("Admitted task 0 edit")
        );
        assert_ne!(
            read_task_doc(&code, &published.local_head, ids[1]).title,
            "Post-plan concurrent SQLite edit"
        );
        // Shared legacy checkout stayed completely untouched on its HEAD and
        // still has the user's concurrent dirty edits intact (exact bytes).
        assert_eq!(
            git_text(&legacy_data, &["rev-parse", "HEAD"]),
            legacy_head_before
        );
        assert_eq!(
            std::fs::read(&dirty_task_path).unwrap(),
            b"{ \"corrupted\": \"checkout edit\" }"
        );
        assert!(rogue_path.exists());
        std::fs::remove_file(&rogue_path).unwrap();
        std::fs::write(&dirty_task_path, &original_task1_bytes).unwrap();

        // 2. Concurrent `sync_ref` advance during ref-only staging/commit MUST
        //    refuse at CAS without overwriting the competing tip or mutating
        //    the legacy checkout! Make an explicit local edit so Phase 2 does
        //    not depend on Phase 1's unexported post-plan edit.
        exchange.a.rename(&ids[..1], "Second admitted task 0 edit");
        let mut competing_doc = read_task_doc(&code, &published.local_head, ids[0]);
        competing_doc.title = "Competing external sync_ref advance".into();
        let mut competing_paths = std::collections::BTreeMap::new();
        competing_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&competing_doc).unwrap()),
        );
        let competing_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &code.join(".git"),
                Some(&published.local_head),
                &competing_paths,
            ))
            .unwrap();
        let competing_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &competing_tree,
                &[published.local_head.as_str()],
                "competing sync_ref tip during export staging",
            ))
            .unwrap();
        let code_hook = code.clone();
        let competing_tip_hook = competing_tip.clone();
        crate::work_service::task_sync_conflict::BEFORE_EXPORT_STAGE.with(|slot| {
            slot.set(Some(Box::new(move || {
                run(
                    &code_hook,
                    &[
                        "update-ref",
                        "refs/engram/data/engram-data",
                        &competing_tip_hook,
                    ],
                );
                Ok(())
            })));
        });
        let cas_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{cas_err:#}").contains("advance the sync branch reference"),
            "competing sync_ref move during staging must refuse at CAS, got: {cas_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            competing_tip,
            "competing sync_ref tip must be preserved on CAS refusal"
        );
        assert_eq!(
            git_text(&legacy_data, &["rev-parse", "HEAD"]),
            legacy_head_before
        );
    }

    #[test]
    fn sync_divergent_merge_revalidates_tip_before_opening_conflict_checkout() {
        let (exchange, marker, remote, base_tip) = setup_migrated_sync_exchange();
        let code = exchange.code().to_path_buf();
        let legacy_data = exchange.checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();
        let ids = exchange.ids();
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let legacy_head_before = base_tip.clone();

        // Create a genuine divergent textual conflict on task 0:
        // local edits task 0 (`--no-push`) while remote independently edits task 0.
        exchange.a.rename(&ids[..1], "Local conflicting title");
        let local = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let local_tip = local.local_head;

        let mut remote_doc = exchange.tree.tasks[0].clone();
        remote_doc.title = "Remote conflicting title".into();
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&remote_doc).unwrap()),
        );
        let _remote_tip = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &base_tip,
            &[base_tip.as_str()],
            "remote conflicting edit",
            &remote_paths,
        );

        // Prepare a competing local tip on top of `local_tip`.
        let mut competing_doc = exchange.tree.tasks[1].clone();
        competing_doc.title = "Competing tip before conflict checkout".into();
        let mut competing_paths = std::collections::BTreeMap::new();
        competing_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&competing_doc).unwrap()),
        );
        let competing_tip = commit_fixture_paths(
            &code,
            &common_dir,
            &local_tip,
            &[local_tip.as_str()],
            "competing local tip before conflict checkout",
            &competing_paths,
        );

        let conflicts_dir = code.join(CONFLICTS_DIR_NAME);
        let info_exclude = common_dir.join("info").join("exclude");
        let info_exclude_before = std::fs::read(&info_exclude).ok();
        let staging_root = common_dir.join("engram-task-sync").join("s");
        let assert_no_leftover_staging_dirs = || {
            if staging_root.exists() {
                for branch_entry in std::fs::read_dir(&staging_root).unwrap() {
                    let branch_dir = branch_entry.unwrap().path();
                    if branch_dir.is_dir() {
                        let leftover: Vec<_> = std::fs::read_dir(&branch_dir)
                            .unwrap()
                            .map(|e| e.unwrap().path())
                            .collect();
                        assert!(
                            leftover.is_empty(),
                            "scratch staging directory must be removed after refusal, found: {leftover:?}"
                        );
                    }
                }
            }
        };

        // Pre-open refusal boundary: `sync_ref` moves AFTER merge preparation
        // queries (`merge-tree`) and BEFORE `open_isolated_conflict` pins or
        // seeds the scratch index.
        let code_a = code.clone();
        let competing_a = competing_tip.clone();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_OPEN.with(|slot| {
            slot.set(Some(Box::new(move || {
                run(
                    &code_a,
                    &["update-ref", "refs/engram/data/engram-data", &competing_a],
                );
                Ok(())
            })));
        });
        let assert_clean_refusal = |phase: &str| {
            assert!(
                !conflicts_dir.exists(),
                "no .engram-conflicts directory may be created ({phase})"
            );
            assert_eq!(
                std::fs::read(&info_exclude).ok(),
                info_exclude_before,
                "info/exclude bytes must remain unchanged ({phase})"
            );
            assert_no_leftover_staging_dirs();
            assert!(
                load_conflict_state(&code, &common_dir, &project_id, "engram-data")
                    .unwrap()
                    .is_none(),
                "no conflict state may be persisted ({phase})"
            );
            assert!(
                git_text(
                    &code,
                    &[
                        "for-each-ref",
                        "--format=%(refname)",
                        "refs/engram/conflicts/"
                    ]
                )
                .is_empty(),
                "no conflict pin ref may remain ({phase})"
            );
            assert_eq!(
                git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
                competing_tip
            );
            assert_eq!(
                git_text(&legacy_data, &["rev-parse", "HEAD"]),
                legacy_head_before
            );
        };
        let err_a = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err_a:#}").contains("sync branch moved before opening conflict checkout"),
            "tip move before conflict open must refuse cleanly, got: {err_a:#}"
        );
        assert_clean_refusal("before open");

        // Post-preopen-ignore-probe refusal boundary: `sync_ref` moves AFTER
        // the awaited pre-open ignore probe and BEFORE creating the scratch
        // staging environment, pinning `incoming_parent`, or writing the
        // scratch index and worktree.
        run(
            &code,
            &["update-ref", "refs/engram/data/engram-data", &local_tip],
        );
        let code_a2 = code.clone();
        let competing_a2 = competing_tip.clone();
        crate::work_service::task_sync_conflict::AFTER_PREOPEN_IGNORE_PROBE_BEFORE_SCRATCH.with(
            |slot| {
                slot.set(Some(Box::new(move || {
                    run(
                        &code_a2,
                        &["update-ref", "refs/engram/data/engram-data", &competing_a2],
                    );
                    Ok(())
                })));
            },
        );
        let err_a2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err_a2:#}").contains(
                "sync branch moved after pre-open ignore probe before creating scratch staging"
            ),
            "tip move after pre-open ignore probe must refuse before scratch staging, got: {err_a2:#}"
        );
        assert_clean_refusal("after pre-open ignore probe");

        // Post-scratch-merge refusal boundary: `sync_ref` moves AFTER scratch
        // merge/scan and immediately BEFORE read-only ignore probing,
        // materializing `.engram-conflicts/<id>/`, and persisting `Opening`.
        run(
            &code,
            &["update-ref", "refs/engram/data/engram-data", &local_tip],
        );
        let code_b = code.clone();
        let competing_b = competing_tip.clone();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_MATERIALIZE.with(|slot| {
            slot.set(Some(Box::new(move || {
                run(
                    &code_b,
                    &["update-ref", "refs/engram/data/engram-data", &competing_b],
                );
                Ok(())
            })));
        });
        let err_b = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err_b:#}")
                .contains("sync branch moved before materializing conflict checkout"),
            "tip move before conflict materialization must refuse cleanly, got: {err_b:#}"
        );
        assert_clean_refusal("before materialize");

        // Pre-guard refusal boundary: `sync_ref` moves right before
        // `HeldSyncRefGuard::acquire` creates `.engram-conflicts/` or persists
        // `Opening` (conflict opening never mutates `info/exclude`).
        run(
            &code,
            &["update-ref", "refs/engram/data/engram-data", &local_tip],
        );
        let code_c = code.clone();
        let competing_c = competing_tip.clone();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_PERSIST.with(|slot| {
            slot.set(Some(Box::new(move || {
                run(
                    &code_c,
                    &["update-ref", "refs/engram/data/engram-data", &competing_c],
                );
                Ok(())
            })));
        });
        let err_c = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{err_c:#}").contains("before persisting conflict checkout"),
            "tip move at durable write boundary must refuse before creating .engram-conflicts/ or persisting Opening, got: {err_c:#}"
        );
        assert_clean_refusal("before persist");

        assert_conflict_ref_guard_blocks_external_update(
            &exchange,
            &marker,
            &push_opts,
            &code,
            &common_dir,
            &legacy_data,
            &project_id,
            &local_tip,
            &competing_tip,
            &legacy_head_before,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn assert_conflict_ref_guard_blocks_external_update(
        exchange: &Exchange,
        marker: &Path,
        push_opts: &FolderSyncOptions<'_>,
        code: &Path,
        common_dir: &Path,
        legacy_data: &Path,
        project_id: &crate::ProjectId,
        local_tip: &str,
        competing_tip: &str,
        legacy_head_before: &str,
    ) {
        // Post-guard contention boundary: once `HeldSyncRefGuard` has acquired
        // Git's expected-ref lock, an isolated, locale-fixed CAS
        // `git update-ref` MUST fail specifically with ref-lock contention on
        // `refs/engram/data/engram-data`, and the exact same command MUST
        // succeed once the guard is released (both via `release()` and on
        // cancellation `Drop`).
        fn run_isolated_cas_update(
            repo: &Path,
            new_tip: &str,
            old_tip: &str,
        ) -> std::io::Result<std::process::Output> {
            isolated_ref_update(repo, "refs/engram/data/engram-data", new_tip, old_tip)
        }
        fn is_git_ref_lock_contention(stderr_lower: &str) -> bool {
            ref_lock_contention(stderr_lower, "refs/engram/data/engram-data")
        }
        run(
            code,
            &["update-ref", "refs/engram/data/engram-data", local_tip],
        );
        // Verify cancellation safety both when dropping an acquired guard
        // directly AND when cancelling mid-flight inside
        // `graceful_abort_or_kill`: `self.child` stays owned by the guard so
        // `Drop` still waits for Git's EOF abort and never strands the lock.
        {
            let _dropped_guard = sync_runtime()
                .block_on(
                    crate::work_service::task_sync_conflict::HeldSyncRefGuard::acquire(
                        code,
                        common_dir,
                        "refs/engram/data/engram-data",
                        local_tip,
                    ),
                )
                .unwrap();
            let while_held = run_isolated_cas_update(code, competing_tip, local_tip).unwrap();
            let while_held_err = String::from_utf8_lossy(&while_held.stderr).to_lowercase();
            assert!(
                !while_held.status.success() && is_git_ref_lock_contention(&while_held_err),
                "expected ref-lock contention while dropped guard is held (status: {}, stderr: {})",
                while_held.status,
                while_held_err.trim()
            );
        }
        let after_drop = run_isolated_cas_update(code, competing_tip, local_tip).unwrap();
        assert!(
            after_drop.status.success(),
            "dropping HeldSyncRefGuard must cleanly remove the ref lock via EOF abort, stderr: {}",
            String::from_utf8_lossy(&after_drop.stderr)
        );
        run(
            code,
            &["update-ref", "refs/engram/data/engram-data", local_tip],
        );
        {
            let mut guard = sync_runtime()
                .block_on(
                    crate::work_service::task_sync_conflict::HeldSyncRefGuard::acquire(
                        code,
                        common_dir,
                        "refs/engram/data/engram-data",
                        local_tip,
                    ),
                )
                .unwrap();
            let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
            crate::work_service::task_sync_conflict::PAUSE_REF_GUARD_CLEANUP
                .with(|slot| slot.set(Some(rx)));
            sync_runtime().block_on(async {
                use std::future::Future;
                let mut cleanup =
                    std::pin::pin!(guard.graceful_abort_or_kill(std::time::Instant::now()));
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                // Deterministically require `Poll::Pending` on the production
                // cleanup wait path (AFTER `stdin`/`stdout` close and after
                // `self.child` is borrowed), then cancel `cleanup` mid-wait.
                assert!(
                    cleanup.as_mut().poll(&mut cx).is_pending(),
                    "graceful_abort_or_kill must suspend in Poll::Pending on the production wait path"
                );
            });
            // Cancelling mid-wait MUST leave `self.child` owned by `guard` so
            // `Drop` still reaps Git and removes the lock (catches any `.take()`
            // before `.await` regression deterministically).
            assert!(
                guard.is_active(),
                "cancelling graceful_abort_or_kill mid-wait must keep child owned by HeldSyncRefGuard"
            );
            drop(guard);
        }
        let after_cancel_cleanup = run_isolated_cas_update(code, competing_tip, local_tip).unwrap();
        assert!(
            after_cancel_cleanup.status.success(),
            "cancelling inside graceful_abort_or_kill must still let Drop cleanly remove the ref lock, stderr: {}",
            String::from_utf8_lossy(&after_cancel_cleanup.stderr)
        );

        // Symref-replacement boundary: if another process replaces the direct
        // `sync_ref` with a symbolic reference pointing to a branch at exact
        // `local_tip` right before `HeldSyncRefGuard::acquire`, the `--no-deref`
        // guard + directness check MUST refuse without locking the referent,
        // creating `.engram-conflicts/`, or persisting `Opening`.
        run(code, &["update-ref", "refs/heads/sym-target", local_tip]);
        let code_sym = code.to_path_buf();
        crate::work_service::task_sync_conflict::BEFORE_CONFLICT_PERSIST.with(|slot| {
            slot.set(Some(Box::new(move || {
                run(
                    &code_sym,
                    &[
                        "symbolic-ref",
                        "refs/engram/data/engram-data",
                        "refs/heads/sym-target",
                    ],
                );
                Ok(())
            })));
        });
        run(
            code,
            &["update-ref", "refs/engram/data/engram-data", local_tip],
        );
        let sym_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(marker, push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{sym_err:#}").contains("symbolic reference"),
            "replacing sync_ref with a symref pointing to local_tip must be refused under --no-deref guard, got: {sym_err:#}"
        );
        assert!(
            !code.join(CONFLICTS_DIR_NAME).exists(),
            "no .engram-conflicts directory may be created when sync_ref became symbolic"
        );
        assert!(
            load_conflict_state(code, common_dir, project_id, "engram-data")
                .unwrap()
                .is_none(),
            "no conflict state may be persisted when sync_ref became symbolic"
        );
        assert!(
            git_text(
                code,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/engram/conflicts/"
                ]
            )
            .is_empty(),
            "no conflict pin ref may remain when sync_ref became symbolic"
        );
        run(
            code,
            &[
                "update-ref",
                "--no-deref",
                "-d",
                "refs/engram/data/engram-data",
            ],
        );
        run(code, &["update-ref", "-d", "refs/heads/sym-target"]);
        run(
            code,
            &["update-ref", "refs/engram/data/engram-data", local_tip],
        );

        let code_d = code.to_path_buf();
        let competing_d = competing_tip.to_owned();
        let local_d = local_tip.to_owned();
        let concurrent_update_blocked =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let concurrent_update_blocked_hook = std::sync::Arc::clone(&concurrent_update_blocked);
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_REF_GUARD_ACQUIRED.with(|slot| {
            slot.set(Some(Box::new(move || {
                let output = run_isolated_cas_update(&code_d, &competing_d, &local_d)?;
                let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
                ensure!(
                    !output.status.success() && is_git_ref_lock_contention(&stderr),
                    "external git update-ref must fail with ref-lock contention while HeldSyncRefGuard holds the lock (status: {}, stderr: {})",
                    output.status,
                    stderr.trim()
                );
                concurrent_update_blocked_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })));
        });
        let code_d2 = code.to_path_buf();
        let competing_d2 = competing_tip.to_owned();
        let local_d2 = local_tip.to_owned();
        let concurrent_update_blocked_before_open =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let concurrent_update_blocked_before_open_hook =
            std::sync::Arc::clone(&concurrent_update_blocked_before_open);
        crate::work_service::task_sync_conflict::AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN.with(
            |slot| {
                slot.set(Some(Box::new(move || {
                    let output = run_isolated_cas_update(&code_d2, &competing_d2, &local_d2)?;
                    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
                    ensure!(
                        !output.status.success() && is_git_ref_lock_contention(&stderr),
                        "external git update-ref must STILL fail with ref-lock contention between Opening and Open while conflict files are materialized (status: {}, stderr: {})",
                        output.status,
                        stderr.trim()
                    );
                    concurrent_update_blocked_before_open_hook
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })));
            },
        );
        let conflict_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(marker, push_opts, |_| {}),
            )
            .unwrap_err();
        assert!(
            conflict_err.downcast_ref::<FolderGitConflict>().is_some(),
            "with external ref update blocked by Git ref lock, conflict checkout should open cleanly, got: {conflict_err:#}"
        );
        assert!(
            concurrent_update_blocked.load(std::sync::atomic::Ordering::SeqCst),
            "AFTER_CONFLICT_REF_GUARD_ACQUIRED must have verified Git rejected the concurrent update-ref"
        );
        assert!(
            concurrent_update_blocked_before_open.load(std::sync::atomic::Ordering::SeqCst),
            "AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN must have verified Git still rejected the concurrent update-ref before conflict files were materialized and Open was persisted"
        );
        assert_eq!(
            git_text(code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_tip,
            "sync_ref must remain at exact local_tip throughout conflict opening"
        );
        let persisted = load_conflict_state(code, common_dir, project_id, "engram-data")
            .unwrap()
            .expect("conflict state must persist cleanly when external ref move is locked out");
        assert_eq!(
            persisted.phase,
            ConflictPhase::Open,
            "conflict state must reach Open while HeldSyncRefGuard holds the lock"
        );
        // Once `HeldSyncRefGuard::release` completes, the EXACT same isolated
        // CAS `update-ref` command succeeds cleanly.
        let after_release = run_isolated_cas_update(code, competing_tip, local_tip).unwrap();
        assert!(
            after_release.status.success(),
            "update-ref must succeed after HeldSyncRefGuard releases the ref lock: {}",
            String::from_utf8_lossy(&after_release.stderr)
        );
        assert_eq!(
            git_text(code, &["rev-parse", "refs/engram/data/engram-data"]),
            competing_tip
        );
        assert_eq!(
            git_text(legacy_data, &["rev-parse", "HEAD"]),
            legacy_head_before
        );
    }

    #[test]
    fn sync_seed_setup_isolates_private_repos_stores_and_avoids_git_launches() {
        // Warm each quiescent seed once, then verify repeated materializations
        // issue zero local Git queries and produce fully isolated checkouts,
        // worktree pointers, bare remotes, and SQLite stores.
        let _warm_unmigrated = setup_sync_exchange();
        let _warm_migrated = setup_migrated_sync_exchange();
        let _warm_memory = setup_memory_sync_exchange();

        let ((e1, marker1, remote1, seed1), queries_unmigrated) =
            crate::work_service::task_sync_folder_counts::counted_queries(|| {
                setup_sync_exchange_with_head(2)
            });
        let ((e2, marker2, remote2, seed2), queries_unmigrated2) =
            crate::work_service::task_sync_folder_counts::counted_queries(|| {
                setup_sync_exchange_with_head(2)
            });
        let ((m1, _, remote_m1, migrated_head), queries_migrated) =
            crate::work_service::task_sync_folder_counts::counted_queries(
                setup_migrated_sync_exchange,
            );
        let ((mem1, _, _, mem_head), queries_memory) =
            crate::work_service::task_sync_folder_counts::counted_queries(
                setup_memory_sync_exchange,
            );

        assert!(
            queries_unmigrated.is_empty()
                && queries_unmigrated2.is_empty()
                && queries_migrated.is_empty()
                && queries_memory.is_empty(),
            "seeded setup must not launch local Git queries: unmigrated={queries_unmigrated:?}, migrated={queries_migrated:?}, memory={queries_memory:?}"
        );
        assert_eq!(seed1, seed2);
        assert_eq!(seed1, migrated_head);
        assert_ne!(mem_head, seed1);

        // Distinct isolated homes, code checkouts, remotes, markers, and SQLite stores.
        assert_ne!(e1.code(), e2.code());
        assert_ne!(e1.checkout, e2.checkout);
        assert_ne!(remote1, remote2);
        assert_ne!(marker1, marker2);
        assert_ne!(e1.a.database(), e2.a.database());

        // Each materialized worktree and origin remote points strictly to its own private copy.
        assert_eq!(
            git_text(e1.code(), &["remote", "get-url", "origin"]),
            git_config_path(&remote1)
        );
        assert_eq!(
            git_text(e2.code(), &["remote", "get-url", "origin"]),
            git_config_path(&remote2)
        );
        assert_eq!(
            git_text(m1.code(), &["remote", "get-url", "origin"]),
            git_config_path(&remote_m1)
        );
        assert_eq!(e1.data().head_commit().unwrap(), seed1);
        assert_eq!(e2.data().head_commit().unwrap(), seed2);

        // Unmigrated seed leaves refs/engram/data/engram-data absent; migrated seeds populate it.
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(e1.code(), "refs/engram/data/engram-data"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sync_runtime()
                .block_on(resolve_ref_oid(m1.code(), "refs/engram/data/engram-data"))
                .unwrap()
                .as_deref(),
            Some(migrated_head.as_str())
        );
        let mem_project_json = git_text(
            mem1.code(),
            &["show", &format!("{mem_head}:.engram/project.json")],
        );
        let mem_env: serde_json::Value = serde_json::from_str(&mem_project_json).unwrap();
        assert_eq!(
            mem_env["memory_profile"],
            serde_json::json!(crate::task_sync::memories::FORMAT)
        );

        // Mutating e1's SQLite store, worktree, and private remote does not leak into e2.
        let ids1 = e1.ids();
        let ids2 = e2.ids();
        e1.a.rename(&ids1[..1], "isolated-e1-only");
        assert_ne!(e1.a.title(ids1[0]), e2.a.title(ids2[0]));
        run(
            &remote1,
            &["update-ref", "refs/heads/only-in-remote1", &seed1],
        );
        assert!(
            sync_runtime()
                .block_on(resolve_ref_oid(&remote2, "refs/heads/only-in-remote1"))
                .unwrap()
                .is_none()
        );
    }

    fn decision_test_actor() -> crate::ActorContext {
        crate::ActorContext {
            actor_id: "architect/main".into(),
            actor_kind: "agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(crate::SessionId("architect/main".into())),
            source_tool: None,
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "test decision".into(),
        }
    }

    #[test]
    fn strict_delta_peer_unrestriction_requeues_local_portable_decision_with_notes_off() {
        let (exchange, marker, remote, _seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let decision_body =
            "Local decision withheld while restricted, must publish on peer unrestrict";

        // Host A records a portable planning decision, then labels the task restricted before syncing.
        let stamp = chrono::Utc::now();
        let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item = store.get_work_item(task_id).unwrap();
        let dec_id = store
            .record_work_planning_decision(
                &crate::domain::RecordWorkPlanningDecisionRequest {
                    project_id: exchange.a.service.project_id.clone(),
                    work_id: task_id,
                    expected_work_revision: item.revision,
                    session_id: crate::SessionId("architect/main".into()),
                    body: decision_body.into(),
                    actor: decision_test_actor(),
                    idempotency_key: "dec-before-restrict".into(),
                    recorded_at: stamp,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .evidence;
        let item = store.get_work_item(task_id).unwrap();
        store
            .revise_work(
                &crate::domain::ReviseWorkRequest {
                    work_id: task_id,
                    expected_revision: item.revision,
                    authority: crate::domain::WorkPlanningAuthority::Project,
                    patch: crate::domain::WorkRevisionPatch {
                        labels: Some(vec!["restricted".into()]),
                        ..Default::default()
                    },
                    actor: decision_test_actor(),
                    idempotency_key: "restrict-before-sync".into(),
                    updated_at: stamp,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        drop(store);

        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };
        let restricted_sync = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let restricted_doc = read_task_doc(&remote, &restricted_sync.local_head, task_id);
        assert!(restricted_doc.labels.iter().any(|l| l == "restricted"));
        assert!(
            restricted_doc.decisions.is_empty(),
            "restricted task sync must not publish decision"
        );

        // Peer removes the `restricted` label on remote (with zero decisions in peer's doc).
        let mut peer_unrestricted = restricted_doc;
        peer_unrestricted.labels.retain(|l| l != "restricted");
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&peer_unrestricted).unwrap()),
        );
        commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &restricted_sync.local_head,
            &[&restricted_sync.local_head],
            "Peer removes restricted label",
            &paths,
        );

        // Ordinary sync on Host A (strict delta, notes_included=false) must detect the
        // newly eligible local decision, recapture it into `unexported`, and publish it.
        let after = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let published_doc = read_task_doc(&remote, &after.local_head, task_id);
        assert!(
            !published_doc.labels.iter().any(|l| l == "restricted"),
            "task must be unrestricted after sync"
        );
        assert_eq!(
            published_doc.decisions.len(),
            1,
            "strict-delta peer unrestriction must requeue and publish the local portable decision"
        );
        assert_eq!(published_doc.decisions[0].id, dec_id);
        assert_eq!(published_doc.decisions[0].body, decision_body);
    }

    #[test]
    fn strict_delta_peer_unrestriction_preserves_late_admitted_shared_decision() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        // 1. Peer 1 adds a late portable planning decision on remote; Host A admits it via strict delta.
        let late_id = crate::ObjectId::mint();
        let late_body =
            "Peer-authored late decision that must survive restricted peer unrestriction";
        let mut doc_with_decision = read_task_doc(&remote, &seed, task_id);
        doc_with_decision
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: late_id.clone(),
                body: late_body.into(),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/peer1".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: chrono::Utc::now(),
            });
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_with_decision).unwrap()),
        );
        let tip_with_decision = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Peer 1 adds late decision",
            &paths,
        );
        let sync1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync1.local_head, tip_with_decision);

        // 2. Peer 1 restricts the task (also adding literal `"decisions"` label) and omits decisions; Host A admits it.
        let mut doc_restricted = doc_with_decision;
        doc_restricted.labels.push("restricted".into());
        doc_restricted.labels.push("decisions".into());
        doc_restricted.labels.sort();
        doc_restricted.labels.dedup();
        doc_restricted.decisions.clear();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_restricted).unwrap()),
        );
        let tip_restricted = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_with_decision,
            &[&tip_with_decision],
            "Peer 1 restricts task",
            &paths,
        );
        let sync2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync2.local_head, tip_restricted);

        // 3. Peer 2 (which first saw the task while restricted and has no knowledge of `late_id`)
        //    removes `"restricted"` with empty `decisions: []`.
        let mut doc_peer_unrestricted = doc_restricted;
        doc_peer_unrestricted.labels.retain(|l| l != "restricted");
        assert!(doc_peer_unrestricted.decisions.is_empty());
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_peer_unrestricted).unwrap()),
        );
        commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_restricted,
            &[&tip_restricted],
            "Peer 2 unrestricts without knowing earlier decision",
            &paths,
        );

        // 4. Host A runs ordinary strict-delta sync (`notes_included: false`):
        //    Host A MUST preserve `late_id`, queue recapture into `unexported`, and republish `late_id`!
        let sync3 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let republished = read_task_doc(&remote, &sync3.local_head, task_id);
        assert!(
            !republished.labels.iter().any(|l| l == "restricted"),
            "task must be unrestricted after sync"
        );
        assert_eq!(
            republished.decisions.len(),
            1,
            "strict-delta peer unrestriction must preserve and republish previously admitted late decision"
        );
        assert_eq!(republished.decisions[0].id, late_id);
        assert_eq!(republished.decisions[0].body, late_body);
    }

    #[test]
    fn strict_delta_peer_unrestriction_with_new_decision_merges_and_republishes_union() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        // 1. Peer 1 adds late decision D1; Host A admits it via strict delta (`notes_included: false`).
        let d1_id = crate::ObjectId::mint();
        let d1_body = "Peer 1 earlier late decision D1 before restriction";
        let mut doc_with_d1 = read_task_doc(&remote, &seed, task_id);
        doc_with_d1
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: d1_id.clone(),
                body: d1_body.into(),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/peer1".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: chrono::Utc::now(),
            });
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_with_d1).unwrap()),
        );
        let tip_d1 = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Peer 1 adds late decision D1",
            &paths,
        );
        let sync1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync1.local_head, tip_d1);

        // 2. Peer 1 restricts the task and omits decisions; Host A admits it.
        let mut doc_restricted = doc_with_d1;
        doc_restricted.labels.push("restricted".into());
        doc_restricted.labels.sort();
        doc_restricted.labels.dedup();
        doc_restricted.decisions.clear();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_restricted).unwrap()),
        );
        let tip_restricted = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_d1,
            &[&tip_d1],
            "Peer 1 restricts task",
            &paths,
        );
        let sync2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync2.local_head, tip_restricted);

        // 3. Peer 2 (which first saw the task while restricted) unrestricts AND authors brand-new D2.
        let d2_id = crate::ObjectId::mint();
        let d2_body = "Peer 2 new decision D2 authored during unrestriction";
        let mut doc_peer_unrestricted_with_d2 = doc_restricted;
        doc_peer_unrestricted_with_d2
            .labels
            .retain(|l| l != "restricted");
        doc_peer_unrestricted_with_d2
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: d2_id.clone(),
                body: d2_body.into(),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/peer2".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: chrono::Utc::now(),
            });
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_peer_unrestricted_with_d2).unwrap()),
        );
        commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_restricted,
            &[&tip_restricted],
            "Peer 2 unrestricts and adds D2",
            &paths,
        );

        // 4. Host A runs ordinary strict-delta sync (`notes_included: false`):
        //    MUST admit cleanly without decision_removal, merge [D1, D2], and republish both!
        let sync3 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let republished = read_task_doc(&remote, &sync3.local_head, task_id);
        assert!(
            !republished.labels.iter().any(|l| l == "restricted"),
            "task must be unrestricted after sync"
        );
        let by_id: std::collections::BTreeMap<crate::ObjectId, String> = republished
            .decisions
            .iter()
            .map(|dec| (dec.id.clone(), dec.body.clone()))
            .collect();
        assert_eq!(
            by_id.len(),
            2,
            "strict-delta peer unrestriction with new decision must merge and republish [D1, D2]: {by_id:?}"
        );
        assert_eq!(by_id.get(&d1_id).map(String::as_str), Some(d1_body));
        assert_eq!(by_id.get(&d2_id).map(String::as_str), Some(d2_body));
    }

    #[test]
    fn strict_delta_native_decision_only_triggers_incremental_export_via_decision_feed() {
        let (exchange, marker, remote, _seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        // Record ONLY a native portable planning decision (no title/label/status edit,
        // so the project evidence feed position stays untouched).
        let stamp = chrono::Utc::now();
        let project_feed_pos = || -> i64 {
            let conn = rusqlite::Connection::open(exchange.a.database()).unwrap();
            conn.query_row(
                "SELECT position FROM work_feed_heads WHERE feed_kind = 'project' AND feed_id = ?1",
                [exchange.a.service.project_id.0.as_str()],
                |row| row.get(0),
            )
            .unwrap()
        };
        let project_feed_before = project_feed_pos();
        let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item = store.get_work_item(task_id).unwrap();
        let dec_body =
            "Standalone native decision published via dedicated project_planning_decisions feed";
        let dec_id = store
            .record_work_planning_decision(
                &crate::domain::RecordWorkPlanningDecisionRequest {
                    project_id: exchange.a.service.project_id.clone(),
                    work_id: task_id,
                    expected_work_revision: item.revision,
                    session_id: crate::SessionId("architect/main".into()),
                    body: dec_body.into(),
                    actor: decision_test_actor(),
                    idempotency_key: "standalone-dec-1".into(),
                    recorded_at: stamp,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .evidence;
        assert!(store.verify_all().unwrap().is_healthy());
        drop(store);
        let project_feed_after = project_feed_pos();
        assert_eq!(
            project_feed_before, project_feed_after,
            "recording a planning decision must not advance the project evidence feed"
        );

        // Ordinary strict-delta sync (`notes_included: false`) MUST still detect the
        // new decision via `FolderHead.decision_position` and publish it to remote!
        let synced = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let published = read_task_doc(&remote, &synced.local_head, task_id);
        assert_eq!(published.decisions.len(), 1);
        assert_eq!(published.decisions[0].id, dec_id);
        assert_eq!(published.decisions[0].body, dec_body);
    }

    #[test]
    fn strict_delta_peer_unrestriction_holds_when_decision_union_exceeds_file_limit() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        // 1. Peer 1 adds nine 60 KiB decisions (~540 KiB, fits within 1 MiB); Host A admits them.
        let chunk = "a".repeat(60 * 1024);
        let mut peer1_ids = Vec::new();
        let mut doc_peer1 = read_task_doc(&remote, &seed, task_id);
        for idx in 0..9 {
            let id = crate::ObjectId::mint();
            peer1_ids.push(id.clone());
            doc_peer1
                .decisions
                .push(crate::task_sync::notes::SharedDecision {
                    id,
                    body: format!("PEER1_DEC_{idx}:{chunk}"),
                    author: crate::task_sync::SharedActor {
                        actor_id: "architect/peer1".into(),
                        actor_kind: "agent".into(),
                    },
                    recorded_at: chrono::Utc::now(),
                });
        }
        doc_peer1.decisions.sort_by(|a, b| a.id.cmp(&b.id));
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_peer1).unwrap()),
        );
        let tip_p1 = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Peer 1 adds nine 60 KiB decisions",
            &paths,
        );
        let sync1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync1.local_head, tip_p1);

        // 2. Peer 1 restricts the task (omitting decisions); Host A admits the restriction.
        let mut doc_restricted = doc_peer1.clone();
        doc_restricted.labels.push("restricted".into());
        doc_restricted.labels.sort();
        doc_restricted.labels.dedup();
        doc_restricted.decisions.clear();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_restricted).unwrap()),
        );
        let tip_restricted = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_p1,
            &[&tip_p1],
            "Peer 1 restricts task",
            &paths,
        );
        let sync2 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync2.local_head, tip_restricted);

        // 3. Peer 2 (which only saw the restricted task) unrestricts it and publishes nine
        //    different 60 KiB decisions (~540 KiB, fits on its own, but union exceeds 1 MiB).
        let chunk2 = "b".repeat(60 * 1024);
        let mut peer2_ids = Vec::new();
        let mut doc_peer2 = doc_restricted.clone();
        doc_peer2.labels.retain(|l| l != "restricted");
        for idx in 0..9 {
            let id = crate::ObjectId::mint();
            peer2_ids.push(id.clone());
            doc_peer2
                .decisions
                .push(crate::task_sync::notes::SharedDecision {
                    id,
                    body: format!("PEER2_DEC_{idx}:{chunk2}"),
                    author: crate::task_sync::SharedActor {
                        actor_id: "architect/peer2".into(),
                        actor_kind: "agent".into(),
                    },
                    recorded_at: chrono::Utc::now(),
                });
        }
        doc_peer2.decisions.sort_by(|a, b| a.id.cmp(&b.id));
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_peer2).unwrap()),
        );
        let tip_p2 = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &tip_restricted,
            &[&tip_restricted],
            "Peer 2 unrestricts with nine 60 KiB decisions",
            &paths,
        );

        // 4. Host A syncs: pre-CAS admission MUST hold the overflowing union as
        //    `decision_size_limit` and refuse to admit it, preserving both Host A's 9
        //    retained decisions and Peer 2's 9 decisions on remote without leaking prose!
        let sync3_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err()
            .to_string();
        assert!(
            sync3_err.contains("decision_size_limit") && sync3_err.contains("1048576"),
            "overflowing unrestriction sync must surface decision_size_limit with byte limit: {sync3_err}"
        );
        assert!(
            !sync3_err.contains("PEER1_DEC_"),
            "error must not leak Peer 1 decision prose"
        );
        assert!(
            !sync3_err.contains("PEER2_DEC_"),
            "error must not leak Peer 2 decision prose"
        );

        // Direct folder import surfaces the exact per-task Held status and reason without admitting.
        let mut store_a = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let profile = crate::task_sync::progress::ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        let exported_before = store_a
            .export_task_sync_folder(&exchange.a.service.project_id, &profile)
            .unwrap();
        let mut incoming_tree = exported_before.tree.clone();
        for task in &mut incoming_tree.tasks {
            if task.id == task_id {
                *task = doc_peer2.clone();
            }
        }
        let apply_res = store_a
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &exchange.a.service.project_id,
                    actor: &decision_test_actor(),
                    tree: &incoming_tree,
                    export_basis: &exported_before.export_basis,
                    profile: &profile,
                    complete: true,
                    now: chrono::Utc::now(),
                },
                "direct-size-hold-check",
            )
            .unwrap();
        let held = apply_res
            .tasks
            .iter()
            .find(|task| task.task == task_id)
            .expect("overflowing task must be reported as refused");
        assert_eq!(held.status, crate::storage::TaskSyncTaskStatus::Refused);
        assert_eq!(held.reason.as_deref(), Some("decision_size_limit"));
        let detail = held.detail.as_deref().unwrap_or("");
        assert!(
            detail.contains("1048576"),
            "detail should cite limit: {detail}"
        );
        assert!(
            !detail.contains("PEER1_DEC_"),
            "detail must not leak Peer 1 prose"
        );
        assert!(
            !detail.contains("PEER2_DEC_"),
            "detail must not leak Peer 2 prose"
        );

        // Subsequent export on Host A stays completely unblocked!
        store_a
            .export_task_sync_folder(&exchange.a.service.project_id, &profile)
            .unwrap();

        // Host A still keeps the task restricted and preserves all 9 of Peer 1's decisions locally!
        let item_a = store_a.get_work_item(task_id).unwrap();
        assert!(
            crate::task_sync::notes::restricted(&item_a.labels),
            "held unrestriction must not overwrite local restricted label"
        );
        for (idx, id) in peer1_ids.iter().enumerate() {
            let (dec, _) = store_a
                .lookup_planning_decision(&exchange.a.service.project_id, task_id, id)
                .unwrap()
                .expect("retained local decision must survive size hold");
            assert!(dec.body.starts_with(&format!("PEER1_DEC_{idx}:")));
        }
        // Remote commit still preserves all 9 of Peer 2's decisions intact!
        let remote_doc = read_task_doc(&remote, &tip_p2, task_id);
        assert_eq!(remote_doc.decisions.len(), 9);
        assert!(store_a.verify_all().unwrap().is_healthy());
    }

    #[test]
    fn strict_delta_decision_bearing_overlap_withholds_inline_and_writes_exact_comparison_dir() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        // 1. Admit a portable planning decision on `task_id` via ordinary notes-off sync.
        let dec_id = crate::ObjectId::mint();
        let dec_body = "DECISION_OVERLAP_SENTINEL_NEVER_INLINE";
        let mut doc_with_dec = read_task_doc(&remote, &seed, task_id);
        doc_with_dec
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: dec_id.clone(),
                body: dec_body.into(),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/peer1".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: chrono::Utc::now(),
            });
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_with_dec).unwrap()),
        );
        let tip_with_dec = commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Add decision before competing edits",
            &paths,
        );
        let sync1 = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        assert_eq!(sync1.local_head, tip_with_dec);

        // 2. Make competing title edits in local SQLite (Host A) and on remote `engram-data`.
        let mut store_a = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item_a = store_a.get_work_item(task_id).unwrap();
        store_a
            .revise_work(
                &crate::domain::ReviseWorkRequest {
                    work_id: task_id,
                    expected_revision: item_a.revision,
                    authority: crate::domain::WorkPlanningAuthority::Project,
                    patch: crate::domain::WorkRevisionPatch {
                        title: Some("Local competing title edit".into()),
                        ..Default::default()
                    },
                    actor: decision_test_actor(),
                    idempotency_key: "local-title-conflict".into(),
                    updated_at: chrono::Utc::now(),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        drop(store_a);

        let mut doc_remote_edit = doc_with_dec.clone();
        doc_remote_edit.title = "Remote competing title edit".into();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_remote_edit).unwrap()),
        );
        let tip_remote_edit = commit_fixture_paths_at_ref(
            &exchange.checkout,
            "refs/heads/engram-data",
            &tip_with_dec,
            &[&tip_with_dec],
            "Remote competing title edit",
            &paths,
        );

        // Advance Host A's data worktree directly to `tip_remote_edit` (simulating an incoming
        // committed branch imported while Host A still has an unexported competing title edit).
        let data = exchange.data();
        run(&exchange.checkout, &["reset", "--hard", &tip_remote_edit]);

        // 3. Default import (without `--comparison-dir`) MUST NOT emit stripped/broken
        //    `task_text_overlaps=` inline or leak decision prose, and MUST direct to
        //    `--comparison-dir`!
        let inline_err = exchange
            .a
            .service
            .import_task_sync_data_folder_observed(
                &data,
                None,
                false,
                false,
                None,
                None,
                None,
                chrono::Utc::now(),
            )
            .unwrap_err();
        let inline_report = format!("{inline_err:#}");
        assert!(
            inline_report.contains("task_text_overlaps=")
                && inline_report.contains("\"operands_omitted\":\"metadata_only\""),
            "default overlap diagnostic must emit metadata-only task_text_overlaps inline: {inline_report}"
        );
        assert!(
            !inline_report.contains(dec_body),
            "default overlap diagnostic must never expand decision prose: {inline_report}"
        );
        assert!(
            inline_report.contains("--comparison-dir"),
            "default overlap diagnostic must direct caller to --comparison-dir: {inline_report}"
        );

        // 4. Rerunning with `--comparison-dir` writes exact unmodified operands (including
        //    the exact `decisions` array!) into the isolated comparison directory.
        let comp_dir = exchange.code().join("decision-overlap-comparisons");
        let mut output = TaskComparisonOutput::new(comp_dir.clone());
        let dir_err = exchange
            .a
            .service
            .import_task_sync_data_folder_observed(
                &data,
                None,
                false,
                false,
                None,
                None,
                Some(&mut output),
                chrono::Utc::now(),
            )
            .unwrap_err();
        let dir_report = format!("{dir_err:#}");
        assert!(
            !dir_report.contains(dec_body),
            "comparison-dir diagnostic itself must never leak decision prose: {dir_report}"
        );
        assert!(output.write().unwrap());
        let resolution_path = comp_dir.join(&tip_remote_edit).join("resolution.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&resolution_path).unwrap()).unwrap();
        let row = &manifest["overlaps"][0];
        assert_eq!(row["base"]["decisions"][0]["id"], dec_id.as_str());
        assert_eq!(row["base"]["decisions"][0]["body"], dec_body);
        assert_eq!(row["local"]["decisions"][0]["id"], dec_id.as_str());
        assert_eq!(row["incoming"]["decisions"][0]["id"], dec_id.as_str());

        // 5. Commit the resolved title directly on `tip_remote_edit` and apply via
        //    `--task-resolution` using the exact comparison manifest written above!
        let mut doc_resolved = doc_with_dec.clone();
        doc_resolved.title = "Merged title preserving decision".into();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(crate::task_sync::pretty(&doc_resolved).unwrap()),
        );
        let tip_resolved = commit_fixture_paths_at_ref(
            &exchange.checkout,
            "refs/heads/engram-data",
            &tip_remote_edit,
            &[&tip_remote_edit],
            "Resolve competing title edit while preserving decision",
            &paths,
        );
        run(&exchange.checkout, &["reset", "--hard", &tip_resolved]);
        let data_resolved = exchange.data();
        let mut resolution_json = manifest;
        resolution_json["resolved_commit"] = serde_json::json!(tip_resolved);
        let resolution: crate::task_sync::folder_resolution::TaskTextResolution =
            serde_json::from_value(resolution_json).unwrap();
        exchange
            .a
            .service
            .import_task_sync_data_folder_observed(
                &data_resolved,
                None,
                false,
                false,
                None,
                Some(&resolution),
                None,
                chrono::Utc::now(),
            )
            .unwrap();
        let store_after = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item_after = store_after.get_work_item(task_id).unwrap();
        assert_eq!(item_after.title, "Merged title preserving decision");
        let (dec_after, _) = store_after
            .lookup_planning_decision(&exchange.a.service.project_id, task_id, &dec_id)
            .unwrap()
            .expect("decision must remain retrievable after --task-resolution");
        assert_eq!(dec_after.body, dec_body);
    }

    #[test]
    fn strict_delta_malformed_decision_operand_refusal_never_echoes_prose() {
        let (exchange, marker, remote, seed) = setup_migrated_sync_exchange();
        let ids = exchange.ids();
        let task_id = ids[0];
        let push_opts = FolderSyncOptions {
            no_push: false,
            ..sync_options()
        };

        let sentinel = "DECISION_MALFORMED_SENTINEL_NEVER_ECHO";
        let mut raw_json: serde_json::Value =
            serde_json::to_value(read_task_doc(&remote, &seed, task_id)).unwrap();
        raw_json["decisions"] = serde_json::json!([sentinel]);
        let mut paths = std::collections::BTreeMap::new();
        paths.insert(
            format!("tasks/{}.json", task_id.0),
            Some(serde_json::to_vec_pretty(&raw_json).unwrap()),
        );
        commit_fixture_paths_at_ref(
            &remote,
            "refs/heads/engram-data",
            &seed,
            &[&seed],
            "Commit malformed decision operand",
            &paths,
        );

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap_err();
        let report = format!("{err:#}");
        assert!(
            !report.contains(sentinel),
            "ordinary sync refusal for malformed decisions must never echo decision prose: {report}"
        );
        assert!(
            report.contains("malformed decisions"),
            "refusal should name the malformed decisions field: {report}"
        );
    }
}

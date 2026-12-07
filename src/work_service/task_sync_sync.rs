//! Ref-only two-way task sync with isolated conflict worktrees.
//!
//! Ordinary `engram task-sync sync` publishes exclusively via compare-and-swap
//! on the unattached local reference `refs/engram/data/<branch>` (keeping the
//! remote branch `refs/heads/<branch>` unchanged) and never writes to any
//! shared checkout. Genuine divergent conflicts are materialized in an isolated
//! detached worktree under `MAIN/.engram-conflicts/<conflict_id>/`, validated
//! by Engram, and published with write-ahead intent before CAS.

use super::{
    LocalWorkService, SyncConflictAction,
    task_sync_conflict::{
        CONFLICTS_DIR_NAME, ConflictPhase, SyncConflictState, SyncExportIntent,
        SyncLegacyJournalMarker, abort_isolated_conflict, acquire_sync_lock,
        admit_fast_forward_layout_and_evidence, admit_memory_retirement_targets_in,
        admit_sync_candidate_commit, branch_staging_dir, export_intent_path,
        finish_published_conflict_cleanup, format_abort_conflict_command,
        format_resolve_conflict_command, has_export_intent, legacy_journal_marker_path,
        load_conflict_state, load_export_intent, load_legacy_journal_marker,
        open_isolated_conflict, parse_merge_tree_conflicted_paths, pin_export_planned_commit,
        publish_conflict_resolution, read_repo_shallow_bytes, remove_export_intent,
        remove_legacy_journal_marker, save_conflict_state_atomic, save_export_intent_atomic,
        save_legacy_journal_marker_atomic, sweep_unreferenced_conflict_staging_and_pins,
        sync_admin_dir, unpin_export_planned_commit,
    },
};
use crate::{
    WorkId,
    storage::{FolderExportConfirmation, TaskSyncTaskResult, TaskSyncTaskStatus},
    task_sync::{
        TaskSyncRefusal,
        data_worktree::{
            self, DataWorktree, IgnorePolicySource, IsolatedMergeEnv, RefTxOp,
            admit_tree_structure_and_bounds_in, atomic_sync_ref_tx_sync,
            build_tree_from_admitted_paths, check_added_paths_not_ignored_in, check_commit_in,
            check_ref_at, check_sync_branch_name, commit_exists_in, commit_tree_in,
            committed_memories_tree_oid_in, ensure_direct_ref_in, filter_and_merge_overrides_in,
            is_ancestor_in, replace_tree_envelope_in, resolve_ref_oid, resolve_sync_repository,
        },
        directory,
        folder_resolution::TaskComparisonOutput,
        git::{self, ordinary},
        memories::{ImportOutcome, KeyImportResult, WithheldKey},
        progress::ExportProfile,
    },
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fmt::{self, Write},
    io,
    path::{Path, PathBuf},
};

enum PrefetchedRemote {
    Unfetched,
    Fetched(Option<String>),
}

const DROPPED_MEMORY_PROFILE: &str =
    "the data history drops its memory profile. Restore the profile before syncing";
const MAX_RECURSIVE_MERGE_BASES: usize = 64;

/// Format the local unattached sync reference for `branch`.
#[must_use]
pub(crate) fn sync_ref_name(branch: &str) -> String {
    format!("refs/engram/data/{branch}")
}

/// Parameters for an ordinary sync.
pub struct FolderSyncOptions<'a> {
    pub remote: &'a str,
    pub branch: &'a str,
    pub origin_machine: Option<&'a str>,
    pub no_push: bool,
    pub include_memories: bool,
    pub conflict_action: SyncConflictAction<'a>,
}

/// Terminal observation of an ordinary sync.
#[derive(Debug, Serialize)]
pub struct FolderSyncReceipt {
    pub local_head: String,
    pub remote_head: Option<String>,
    pub pushed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_tasks: Vec<TaskSyncTaskResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld_memories: Vec<WithheldKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_notice: Option<String>,
}

/// An isolated Git merge conflict prepared for text resolution outside any
/// shared checkout.
pub struct FolderGitConflict {
    conflict_id: String,
    conflict_worktree: PathBuf,
    remote: String,
    branch: String,
    no_push: bool,
    local_parent: String,
    incoming_parent: String,
    tasks: Vec<git::GitTaskConflict>,
    validation_detail: Option<String>,
}

impl fmt::Debug for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FolderGitConflict")
            .field("conflict_id", &self.conflict_id)
            .field("conflict_worktree", &self.conflict_worktree)
            .field("remote", &self.remote)
            .field("branch", &self.branch)
            .field("no_push", &self.no_push)
            .field("local_parent", &self.local_parent)
            .field("incoming_parent", &self.incoming_parent)
            .field("task_count", &self.tasks.len())
            .field("validation_detail", &self.validation_detail)
            .finish()
    }
}

impl fmt::Display for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dir = crate::terminal_error_command(
            &self.conflict_worktree.join(".engram").display().to_string(),
        );
        let resolve_cmd = format_resolve_conflict_command(
            &self.conflict_id,
            &self.remote,
            &self.branch,
            self.no_push,
        );
        let abort_keep_cmd = format_abort_conflict_command(&self.conflict_id, &self.branch, false);
        let abort_discard_cmd =
            format_abort_conflict_command(&self.conflict_id, &self.branch, true);
        if let Some(detail) = &self.validation_detail {
            write!(
                formatter,
                "the merged data tree failed validation ({}); edit the files under {dir} and resume with `{resolve_cmd}` (or cancel with `{abort_keep_cmd}` or `{abort_discard_cmd}`).",
                super::terminal_error_line(detail),
            )
        } else {
            write!(
                formatter,
                "the data merge has conflicts; edit the conflicted files under {dir} and resume with `{resolve_cmd}` (or cancel with `{abort_keep_cmd}` or `{abort_discard_cmd}`).",
            )
        }
    }
}

impl std::error::Error for FolderGitConflict {}

impl FolderGitConflict {
    #[must_use]
    pub fn conflict_id(&self) -> &str {
        &self.conflict_id
    }

    #[must_use]
    pub fn conflict_worktree(&self) -> &Path {
        &self.conflict_worktree
    }

    #[must_use]
    pub fn local_parent(&self) -> &str {
        &self.local_parent
    }

    #[must_use]
    pub fn incoming_parent(&self) -> &str {
        &self.incoming_parent
    }

    /// Stream the exact stage text as a single JSON array.
    ///
    /// # Errors
    /// Returns serialization or output errors.
    pub fn write_json(&self, output: impl io::Write) -> serde_json::Result<()> {
        self.tasks
            .serialize(&mut serde_json::Serializer::with_formatter(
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
    #[allow(clippy::too_many_lines)]
    pub async fn sync_task_folder_with_comparisons(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
        mut comparisons: Option<&mut TaskComparisonOutput>,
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

        // Handle explicit `--abort-conflict` before touching remote or running sync.
        if let SyncConflictAction::Abort { id, mode } = options.conflict_action {
            let state = load_conflict_state(
                &code_checkout,
                &common_git_dir,
                &self.project_id,
                options.branch,
            )?
            .context("no open sync conflict is recorded for this project and branch")?;
            ensure!(
                state.conflict_id == id,
                "open conflict id is {}, not {id}",
                state.conflict_id
            );
            let notice =
                abort_isolated_conflict(&code_checkout, &common_git_dir, &state, mode).await?;
            let local_head = resolve_ref_oid(&code_checkout, &sync_ref)
                .await?
                .unwrap_or_else(|| state.local_parent.clone());
            return Ok(FolderSyncReceipt {
                local_head,
                remote_head: None,
                pushed: false,
                held_tasks: Vec::new(),
                withheld_memories: Vec::new(),
                conflict_notice: notice,
            });
        }

        // Validate remote configuration immediately after the abort path,
        // BEFORE export-intent recovery, legacy migration/adoption, or conflict
        // resolution can mutate any ref, SQLite state, or conflict record.
        ordinary::checked(
            git::command(&code_checkout, &["remote", "get-url", "--", options.remote]),
            "read the configured data remote",
        )
        .await?;

        // Reject tampered symbolic sync refs before reading or recovering
        // pending conflict/export state against `sync_ref`.
        ensure_direct_ref_in(&code_checkout, &sync_ref).await?;

        // Load and validate any open conflict record BEFORE legacy descendant
        // adoption or export recovery so remote/no-push/action mismatches fail
        // closed without mutating `sync_ref`, and unresolved conflicts defer
        // legacy adoption rather than moving `sync_ref` away from `local_parent`.
        let existing_conflict = load_conflict_state(
            &code_checkout,
            &common_git_dir,
            &self.project_id,
            options.branch,
        )?;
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
                let resolve_cmd = format_resolve_conflict_command(
                    &state.conflict_id,
                    &state.remote,
                    &state.branch,
                    state.no_push,
                );
                let abort_keep_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, false);
                ensure!(
                    options.remote == state.remote,
                    "open conflict {} is bound to remote {}, not {}; rerun with `{resolve_cmd}`",
                    state.conflict_id,
                    crate::terminal_error_command(&state.remote),
                    crate::terminal_error_command(options.remote),
                );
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
                let resolve_cmd = format_resolve_conflict_command(
                    &state.conflict_id,
                    &state.remote,
                    &state.branch,
                    state.no_push,
                );
                let abort_keep_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, false);
                let abort_discard_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, true);
                if already_published {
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
                    bail!(
                        "an isolated sync conflict ({}) is open at {} (local_parent={}, incoming_parent={}); resolve the files and run `{resolve_cmd}` or cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`)",
                        state.conflict_id,
                        crate::terminal_error_command(
                            &state.conflict_worktree.display().to_string()
                        ),
                        state.local_parent,
                        state.incoming_parent,
                    );
                }
            }
            (SyncConflictAction::None, None) => {}
            (SyncConflictAction::Abort { .. }, _) => unreachable!(),
        }

        let mut verified_memory_tree: Option<(Option<String>, u64)> = None;
        let mut first_fetch = PrefetchedRemote::Unfetched;
        let mut admitted: Option<(String, String)> = None;
        let mut sync_tip = if existing_conflict.is_some() {
            // While an unresolved or awaiting-import conflict owns `sync_ref`,
            // defer legacy descendant adoption so `sync_ref` stays pinned at
            // `state.local_parent` until conflict resolution or recovery closes.
            let tip = resolve_ref_oid(&code_checkout, &sync_ref)
                .await?
                .context("sync reference missing while resolving or recovering an open conflict")?;
            let _ = self.validate_sync_enrollment_and_profile(
                &code_checkout,
                &tip,
                options.origin_machine,
            )?;
            self.recover_pending_export_intent(
                &code_checkout,
                &common_git_dir,
                options.branch,
                &sync_ref,
                &tip,
                &on_retirement,
                comparisons.as_deref_mut(),
            )
            .await?;
            tip
        } else {
            // If `sync_ref` already exists, validate enrollment and
            // `--origin-machine` BEFORE recovering any pending write-ahead
            // export intent or running legacy-branch descendant admission.
            if let Some(existing_sync_tip) = resolve_ref_oid(&code_checkout, &sync_ref).await? {
                let _ = self.validate_sync_enrollment_and_profile(
                    &code_checkout,
                    &existing_sync_tip,
                    options.origin_machine,
                )?;
                self.recover_pending_export_intent(
                    &code_checkout,
                    &common_git_dir,
                    options.branch,
                    &sync_ref,
                    &existing_sync_tip,
                    &on_retirement,
                    comparisons.as_deref_mut(),
                )
                .await?;
            }

            // First-time migration from `refs/heads/<branch>` -> `refs/engram/data/<branch>`
            // and ongoing legacy-branch divergence guard. Enrollment and
            // `--origin-machine` are validated on the candidate commit before
            // any ref transaction mutates `sync_ref`.
            let tip = Box::pin(self.admit_or_migrate_sync_ref(
                marker,
                &code_checkout,
                &common_git_dir,
                &legacy_checkout,
                options.remote,
                options.branch,
                &sync_ref,
                &legacy_ref,
                options.origin_machine,
                &on_retirement,
                comparisons.as_deref_mut(),
                &mut verified_memory_tree,
                &mut first_fetch,
                &mut admitted,
            ))
            .await?;

            // Clean up or finish any export intent against the admitted `sync_tip`
            // (for example after first-time migration or if `sync_tip` advanced).
            self.recover_pending_export_intent(
                &code_checkout,
                &common_git_dir,
                options.branch,
                &sync_ref,
                &tip,
                &on_retirement,
                comparisons.as_deref_mut(),
            )
            .await?;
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

        let (mut basis, profile) = self.validate_sync_enrollment_and_profile(
            &code_checkout,
            &sync_tip,
            options.origin_machine,
        )?;
        let sync_tip_before_conflict = sync_tip.clone();

        match (options.conflict_action, existing_conflict) {
            (SyncConflictAction::Resolve(_), Some(mut state)) => {
                let abort_keep_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, false);
                // Persist the effective prepare-only intent in the Publishing
                // record BEFORE CAS so a post-CAS crash followed by plain sync
                // never pushes a resolution invoked with `--no-push`.
                state.no_push |= options.no_push;
                let expected_local_parent = state.local_parent.clone();
                let validated_incoming_parent = state.incoming_parent.clone();
                let resolve_comparisons = comparisons.as_deref_mut();
                let remote_for_resolve = options.remote;
                let branch_for_resolve = options.branch;
                let (published, resolved_memories, already_imported_in_tx) =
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
                        |candidate| {
                            let code_checkout = code_checkout.clone();
                            let validated_incoming_parent = validated_incoming_parent.clone();
                            let first_fetch = &mut first_fetch;
                            let admitted = &mut admitted;
                            async move {
                                let (fetched, prefetched_admitted) = self
                                    .fetch_and_check_memory_revisions(
                                        &code_checkout,
                                        remote_for_resolve,
                                        branch_for_resolve,
                                        &candidate,
                                        Some(validated_incoming_parent.as_str()),
                                        true,
                                    )
                                    .await?;
                                *first_fetch = PrefetchedRemote::Fetched(fetched);
                                *admitted = prefetched_admitted;
                                Ok(())
                            }
                        },
                        |candidate, include_memories, publish_on_admitted| {
                            let (receipt, memory_bytes) =
                                self.import_and_publish_conflict_resolution_from_ref(
                                    &code_checkout,
                                    &sync_ref,
                                    &expected_local_parent,
                                    candidate,
                                    include_memories,
                                    &on_retirement,
                                    resolve_comparisons,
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
                                                rejected,
                                            );
                                            bail!(
                                                "merge candidate commit {candidate} failed pre-CAS importer admission: {reason}; release any blocking claim or cancel with `{abort_keep_cmd}` and rerun sync so unpublished local edits export before re-merging"
                                            );
                                        }
                                        publish_on_admitted()
                                    },
                                    Utc::now(),
                                )?;
                            if include_memories && !receipt.memory_partial {
                                let oid =
                                    committed_memories_tree_oid_in(&code_checkout, candidate)?;
                                verified_memory_tree = Some((oid, memory_bytes));
                            }
                            Ok(())
                        },
                    ))
                    .await?;
                sync_tip = published;
                if !already_imported_in_tx {
                    let published_basis =
                        directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                            .context("published conflict commit missing .engram/project.json")?;
                    let import_memories = resolved_memories || published_basis.memory_capable;
                    let (receipt, memory_bytes) =
                        self.import_and_publish_conflict_resolution_from_ref(
                            &code_checkout,
                            &sync_ref,
                            &sync_tip,
                            &sync_tip,
                            import_memories,
                            &on_retirement,
                            comparisons.as_deref_mut(),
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
                                    bail!(
                                        "published conflict commit {sync_tip} could not finish importing into SQLite: {reason}"
                                    );
                                }
                                Ok(())
                            },
                            Utc::now(),
                        )?;
                    if import_memories && !receipt.memory_partial {
                        let oid = committed_memories_tree_oid_in(&code_checkout, &sync_tip)?;
                        verified_memory_tree = Some((oid, memory_bytes));
                    }
                }
                // Retain the published conflict state (including its bound
                // `remote` and `no_push` policy) until this invocation finishes
                // its follow-up fetch/import/export/push cleanly, so an offline
                // `ls-remote`/`fetch` failure after a `--no-push` resolution
                // never drops the `--no-push` guard before the next sync.
                pending_conflict_cleanup = Some(state);
            }
            (SyncConflictAction::None, Some(mut state)) => {
                // If an earlier `--resolve-conflict` already published its planned
                // commit before crashing, idempotently finish importing and cleanup;
                // otherwise refuse ordinary sync while the conflict is open.
                let resolve_cmd = format_resolve_conflict_command(
                    &state.conflict_id,
                    &state.remote,
                    &state.branch,
                    state.no_push,
                );
                let abort_keep_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, false);
                let abort_discard_cmd =
                    format_abort_conflict_command(&state.conflict_id, &state.branch, true);
                if let Some(planned) = state.planned_merge_oid.clone()
                    && (sync_tip == planned
                        || (commit_exists_in(&code_checkout, &planned).await?
                            && is_ancestor_in(&code_checkout, &planned, &sync_tip).await?))
                {
                    state.phase = ConflictPhase::PublishedAwaitingImport;
                    save_conflict_state_atomic(&common_git_dir, &state)?;
                    let published_basis =
                        directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                            .context("published conflict commit missing .engram/project.json")?;
                    let (receipt, memory_bytes) =
                        self.import_and_publish_conflict_resolution_from_ref(
                            &code_checkout,
                            &sync_ref,
                            &sync_tip,
                            &sync_tip,
                            published_basis.memory_capable,
                            &on_retirement,
                            comparisons.as_deref_mut(),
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
                                    bail!(
                                        "published conflict commit {sync_tip} could not finish importing into SQLite: {reason}"
                                    );
                                }
                                Ok(())
                            },
                            Utc::now(),
                        )?;
                    if published_basis.memory_capable && !receipt.memory_partial {
                        let oid = committed_memories_tree_oid_in(&code_checkout, &sync_tip)?;
                        verified_memory_tree = Some((oid, memory_bytes));
                    }
                    pending_conflict_cleanup = Some(state);
                } else {
                    bail!(
                        "an isolated sync conflict ({}) is open at {} (local_parent={}, incoming_parent={}); resolve the files and run `{resolve_cmd}` or cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`)",
                        state.conflict_id,
                        crate::terminal_error_command(
                            &state.conflict_worktree.display().to_string()
                        ),
                        state.local_parent,
                        state.incoming_parent,
                    );
                }
            }
            (SyncConflictAction::None, None) => {}
            (SyncConflictAction::Resolve(_), None) | (SyncConflictAction::Abort { .. }, _) => {
                unreachable!()
            }
        }

        if sync_tip != sync_tip_before_conflict {
            check_commit_in(&code_checkout, &sync_tip)?;
            basis = directory::committed_folder_basis_in(&code_checkout, &sync_tip)?
                .context("initialize and import the committed data folder before syncing")?;
        }

        // Check an already resolved memory commit against the fetched tip
        // before importing the resolution into SQLite (reusing any prefetch
        // already validated during legacy-descendant adoption).
        if matches!(first_fetch, PrefetchedRemote::Unfetched) && basis.memory_capable {
            let (fetched, prefetched_admitted) = self
                .fetch_and_check_memory_revisions(
                    &code_checkout,
                    options.remote,
                    options.branch,
                    &sync_tip,
                    None,
                    false,
                )
                .await?;
            first_fetch = PrefetchedRemote::Fetched(fetched);
            admitted = prefetched_admitted;
        }

        let mut sync_memories = basis.memory_capable;
        let mut held_tasks = self.import_sync_commit(
            &code_checkout,
            &sync_ref,
            &sync_tip,
            sync_memories,
            &on_retirement,
            None,
            None,
            comparisons.as_deref_mut(),
            Some(&mut verified_memory_tree),
        )?;
        let mut withheld_memories = self
            .export_sync_ref(
                &code_checkout,
                &common_git_dir,
                options.branch,
                &sync_ref,
                &mut sync_tip,
                &profile,
                sync_memories,
                &on_retirement,
                &mut held_tasks,
                comparisons.as_deref_mut(),
                &mut verified_memory_tree,
            )
            .await?;

        for _ in 0..2 {
            let incoming = match std::mem::replace(&mut first_fetch, PrefetchedRemote::Unfetched) {
                PrefetchedRemote::Fetched(incoming) => incoming,
                PrefetchedRemote::Unfetched => {
                    let incoming =
                        fetch(&code_checkout, options.remote, options.branch, &sync_tip).await?;
                    if sync_memories
                        && let Some(remote_tip) = incoming.as_deref()
                        && sync_tip != remote_tip
                    {
                        git::require_immutable_memory_revisions(
                            &code_checkout,
                            &self.project_id,
                            remote_tip,
                            &sync_tip,
                        )?;
                    }
                    incoming
                }
            };
            let merged_outcome = match incoming.as_deref() {
                Some(incoming) => {
                    Box::pin(self.merge_sync_ref(
                        &code_checkout,
                        &common_git_dir,
                        options.remote,
                        options.branch,
                        options.no_push,
                        &sync_ref,
                        &mut sync_tip,
                        incoming,
                        &basis,
                        sync_memories,
                        &on_retirement,
                        &held_tasks,
                        comparisons.as_deref_mut(),
                        &mut verified_memory_tree,
                    ))
                    .await?
                }
                None => None,
            };
            if let (Some((merged_memories, imported_held)), Some(incoming)) =
                (merged_outcome.as_ref(), incoming.as_ref())
            {
                sync_memories = *merged_memories;
                if incoming != &sync_tip {
                    self.require_sync_memory_publication(&code_checkout, incoming, &sync_tip)?;
                    admitted = Some((incoming.clone(), sync_tip.clone()));
                }
                held_tasks = imported_held.clone();
            }
            if merged_outcome.is_some() || (options.include_memories && !sync_memories) {
                sync_memories |= options.include_memories;
                withheld_memories = self
                    .export_sync_ref(
                        &code_checkout,
                        &common_git_dir,
                        options.branch,
                        &sync_ref,
                        &mut sync_tip,
                        &profile,
                        sync_memories,
                        &on_retirement,
                        &mut held_tasks,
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
                self.require_sync_memory_publication(&code_checkout, remote_tip, &sync_tip)?;
            }
            if options.no_push || same {
                if let Some(published_state) = pending_conflict_cleanup.take() {
                    conflict_notice = finish_published_conflict_cleanup(
                        &code_checkout,
                        &common_git_dir,
                        &published_state,
                    )
                    .await?;
                }
                return Ok(FolderSyncReceipt {
                    local_head: sync_tip,
                    remote_head: incoming,
                    pushed: false,
                    held_tasks,
                    withheld_memories,
                    conflict_notice,
                });
            }
            // Recheck the legacy branch before pushing so an unpublished legacy
            // commit created while a conflict was open or being resolved is
            // never silently bypassed by remote publication.
            if let Some(legacy_tip) = resolve_ref_oid(&code_checkout, &legacy_ref).await?
                && legacy_tip != sync_tip
                && !is_ancestor_in(&code_checkout, &legacy_tip, &sync_tip).await?
            {
                if let Some(published_state) = pending_conflict_cleanup.as_ref() {
                    let clear_cmd = format_resolve_conflict_command(
                        &published_state.conflict_id,
                        &published_state.remote,
                        &published_state.branch,
                        true,
                    );
                    bail!(
                        "legacy data branch {legacy_ref} ({legacy_tip}) contains commits not included in {sync_ref} ({sync_tip}); run `{clear_cmd}` to close the published conflict record first, then reconcile or rerun sync before pushing"
                    );
                }
                bail!(
                    "legacy data branch {legacy_ref} ({legacy_tip}) contains commits not included in {sync_ref} ({sync_tip}); preserve or reconcile those legacy commits before pushing"
                );
            }
            check_ref_at(&code_checkout, &sync_ref, &sync_tip)?;
            if push(&code_checkout, options.remote, options.branch, &sync_tip).await? {
                if let Some(published_state) = pending_conflict_cleanup.take() {
                    conflict_notice = finish_published_conflict_cleanup(
                        &code_checkout,
                        &common_git_dir,
                        &published_state,
                    )
                    .await?;
                }
                return Ok(FolderSyncReceipt {
                    local_head: sync_tip.clone(),
                    remote_head: Some(sync_tip),
                    pushed: true,
                    held_tasks,
                    withheld_memories,
                    conflict_notice,
                });
            }
        }
        bail!(
            "the data branch rejected two pushes; the local commit is preserved on {sync_ref}. Check the remote branch and run task-sync sync again"
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn recover_pending_export_intent(
        &self,
        code_checkout: &Path,
        common_git_dir: &Path,
        branch: &str,
        sync_ref: &str,
        sync_tip: &str,
        on_retirement: &impl Fn(&ImportOutcome),
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<()> {
        let Some(intent) = load_export_intent(common_git_dir, &self.project_id, branch)? else {
            return Ok(());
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
            return Ok(());
        }
        if !landed {
            remove_export_intent(common_git_dir, &self.project_id, branch)?;
            let _ = unpin_export_planned_commit(code_checkout, &self.project_id, branch).await;
            return Ok(());
        }
        let now = Utc::now();
        let lookup = ExportProfile {
            include_notes: intent.next_head.profile.include_notes,
            origin_machine: None,
        };
        let recorded = self.task_sync_folder_head(&lookup, now)?;
        let recorded_commit = match recorded.as_ref() {
            Some((_, head))
                if matches!(head.disk, crate::storage::FolderDisk::Written { .. })
                    && !head.rewritten =>
            {
                self.read_store_at(now)?
                    .task_sync_folder_import_basis(head)?
                    .map(|basis| basis.commit)
            }
            Some((_, head)) => head.import_basis().map(|basis| basis.commit),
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
                        head: existing_head,
                        commit: intent.planned_commit_oid.clone(),
                        task_bytes: intent.task_bytes,
                        changes,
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
            let _ = self.import_sync_commit(
                code_checkout,
                sync_ref,
                &intent.planned_commit_oid,
                intent.include_memories,
                on_retirement,
                Some(&intent.confirming_holds),
                Some(&confirmation),
                comparisons,
                None,
            )?;
        }
        remove_export_intent(common_git_dir, &self.project_id, branch)?;
        let _ = unpin_export_planned_commit(code_checkout, &self.project_id, branch).await;
        Ok(())
    }

    fn validate_sync_enrollment_and_profile(
        &self,
        code_checkout: &Path,
        commit_oid: &str,
        origin_machine: Option<&str>,
    ) -> Result<(directory::FolderBasis, ExportProfile)> {
        check_commit_in(code_checkout, commit_oid)?;
        let basis = directory::committed_folder_basis_in(code_checkout, commit_oid)?
            .context("initialize and import the committed data folder before syncing")?;
        let (_, head) = self
            .task_sync_folder_head(&basis.profile, Utc::now())?
            .filter(|(_, head)| {
                head.source.is_some() || !matches!(head.disk, crate::storage::FolderDisk::Unbound)
            })
            .context("import the committed data folder to enroll this host before syncing")?;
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
        Ok((basis, profile))
    }

    async fn fetch_and_check_memory_revisions(
        &self,
        code_checkout: &Path,
        remote: &str,
        branch: &str,
        candidate_tip: &str,
        already_validated_parent: Option<&str>,
        check_divergent_retirements: bool,
    ) -> Result<(Option<String>, Option<(String, String)>)> {
        let incoming = fetch(code_checkout, remote, branch, candidate_tip).await?;
        let mut admitted = None;
        if let Some(incoming) = &incoming
            && incoming != candidate_tip
        {
            if already_validated_parent == Some(incoming.as_str()) {
                admitted = Some((incoming.clone(), candidate_tip.to_owned()));
                return Ok((Some(incoming.clone()), admitted));
            }
            let base = merge_base(code_checkout, candidate_tip, incoming).await?;
            if base == *incoming {
                self.require_sync_memory_publication(code_checkout, incoming, candidate_tip)?;
                admitted = Some((incoming.clone(), candidate_tip.to_owned()));
            } else if base == candidate_tip {
                // Pure fast-forward: the remote tip is strictly ahead of
                // `candidate_tip`, so forward fast-forward admission validates
                // incoming additions and peer retirements directly.
                git::require_immutable_memory_revisions(
                    code_checkout,
                    &self.project_id,
                    incoming,
                    candidate_tip,
                )?;
            } else {
                if check_divergent_retirements {
                    let retired = git::divergent_memory_retirements(
                        code_checkout,
                        &self.project_id,
                        incoming,
                        candidate_tip,
                    )?;
                    if !retired.is_empty() {
                        self.read_store_at(Utc::now())?
                            .require_known_memory_retirements(&self.project_id, &retired)?;
                    }
                } else {
                    git::require_immutable_memory_revisions(
                        code_checkout,
                        &self.project_id,
                        incoming,
                        candidate_tip,
                    )?;
                }
                git::require_immutable_memory_revisions(
                    code_checkout,
                    &self.project_id,
                    &base,
                    candidate_tip,
                )?;
            }
        }
        Ok((incoming, admitted))
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_or_migrate_sync_ref(
        &self,
        marker: &Path,
        code_checkout: &Path,
        common_git_dir: &Path,
        legacy_checkout: &Path,
        remote: &str,
        branch: &str,
        sync_ref: &str,
        legacy_ref: &str,
        origin_machine: Option<&str>,
        on_retirement: &impl Fn(&ImportOutcome),
        mut comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<String> {
        ensure_direct_ref_in(code_checkout, sync_ref).await?;
        let existing_sync = resolve_ref_oid(code_checkout, sync_ref).await?;
        let foreign_marker = self
            .recover_settled_legacy_journal(
                marker,
                code_checkout,
                common_git_dir,
                legacy_checkout,
                branch,
                sync_ref,
                existing_sync.as_deref(),
                on_retirement,
                comparisons.as_deref_mut(),
                verified_memory_tree,
            )
            .await?;

        if let Some(sync_tip) = existing_sync {
            let existing_legacy = resolve_ref_oid(code_checkout, legacy_ref).await?;
            if let Some(legacy_tip) = existing_legacy
                && legacy_tip != sync_tip
                && !is_ancestor_in(code_checkout, &legacy_tip, &sync_tip).await?
            {
                if is_ancestor_in(code_checkout, &sync_tip, &legacy_tip).await? {
                    return Box::pin(self.adopt_legacy_descendant_commit(
                        marker,
                        code_checkout,
                        common_git_dir,
                        legacy_checkout,
                        remote,
                        branch,
                        sync_ref,
                        legacy_ref,
                        sync_tip,
                        legacy_tip,
                        origin_machine,
                        foreign_marker.as_ref(),
                        on_retirement,
                        comparisons,
                        verified_memory_tree,
                        first_fetch,
                        admitted,
                    ))
                    .await;
                }
                bail!(
                    "legacy data branch {legacy_ref} ({legacy_tip}) has commits not contained in {sync_ref} ({sync_tip}); reconcile the diverged legacy branch before syncing"
                );
            }
            return Ok(sync_tip);
        }

        Box::pin(self.migrate_legacy_branch_to_sync_ref(
            marker,
            code_checkout,
            common_git_dir,
            legacy_checkout,
            remote,
            branch,
            sync_ref,
            legacy_ref,
            origin_machine,
            foreign_marker.as_ref(),
            on_retirement,
            comparisons,
            verified_memory_tree,
            first_fetch,
            admitted,
        ))
        .await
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
        on_retirement: &impl Fn(&ImportOutcome),
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Option<SyncLegacyJournalMarker>> {
        let Some(pending_marker) =
            load_legacy_journal_marker(common_git_dir, &self.project_id, branch)?
        else {
            return Ok(None);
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
            return Ok(Some(pending_marker));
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
                            let _ = self.import_sync_commit(
                                code_checkout,
                                sync_ref,
                                &pending_marker.candidate_commit,
                                pending_marker.include_memories,
                                on_retirement,
                                None,
                                Some(&proof),
                                comparisons,
                                Some(verified_memory_tree),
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
        Ok(None)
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
        remote: &str,
        branch: &str,
        sync_ref: &str,
        legacy_ref: &str,
        sync_tip: String,
        legacy_tip: String,
        origin_machine: Option<&str>,
        foreign_marker: Option<&SyncLegacyJournalMarker>,
        on_retirement: &impl Fn(&ImportOutcome),
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<String> {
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
        let (recorded_head_id, recorded_basis_commit, recorded_memory_capable) = self
            .read_recorded_legacy_basis(
                code_checkout,
                &candidate_legacy,
                &sync_basis.profile,
                sync_basis.memory_capable,
            )?;
        let required_memory_capable = sync_basis.memory_capable || recorded_memory_capable;
        let adopted_memories = admit_sync_candidate_commit(
            code_checkout,
            &self.project_id,
            &candidate_legacy,
            sync_basis.profile.include_notes,
            required_memory_capable,
        )?;
        let include_memories = required_memory_capable || adopted_memories;
        if include_memories {
            self.require_sync_fast_forward_memory_publication(
                code_checkout,
                &sync_tip,
                &candidate_legacy,
            )?;
            if let Some(recorded_commit) = recorded_basis_commit.as_deref()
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
        let _ = self.validate_sync_enrollment_and_profile(
            code_checkout,
            &candidate_legacy,
            origin_machine,
        )?;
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
        if include_memories {
            let (fetched, prefetched_admitted) = self
                .fetch_and_check_memory_revisions(
                    code_checkout,
                    remote,
                    branch,
                    &candidate_legacy,
                    None,
                    true,
                )
                .await?;
            *first_fetch = PrefetchedRemote::Fetched(fetched);
            *admitted = prefetched_admitted;
        }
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
            on_retirement,
            legacy_recovery
                .as_ref()
                .and_then(|(recovery, _, _)| recovery.confirmation.as_ref()),
            Some(&recorded_head_id),
            comparisons,
            |_meta| Ok(()),
            |outcome, _meta| {
                let rejected_tasks: Vec<&TaskSyncTaskResult> = outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|task| {
                        task.status != TaskSyncTaskStatus::Applied
                            && !task_hold_admitted(task, None)
                    })
                    .collect();
                if outcome.memory_partial || !rejected_tasks.is_empty() {
                    let reason = first_outcome_unapplied_reason(&outcome.memories, rejected_tasks);
                    bail!(
                        "legacy descendant commit {candidate_legacy} failed pre-CAS importer admission: {reason}"
                    );
                }
                atomic_sync_ref_tx_sync(
                    code_checkout,
                    &[
                        RefTxOp::Verify {
                            reference: legacy_ref,
                            oid: &candidate_legacy,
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
        remote: &str,
        branch: &str,
        sync_ref: &str,
        legacy_ref: &str,
        origin_machine: Option<&str>,
        foreign_marker: Option<&SyncLegacyJournalMarker>,
        on_retirement: &impl Fn(&ImportOutcome),
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
        first_fetch: &mut PrefetchedRemote,
        admitted: &mut Option<(String, String)>,
    ) -> Result<String> {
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
        let legacy_basis = directory::committed_folder_basis_in(code_checkout, &tip)?
            .context("initialize and import the committed data folder before syncing")?;
        let (recorded_head_id, recorded_basis_commit, recorded_memory_capable) = self
            .read_recorded_legacy_basis(
                code_checkout,
                &tip,
                &legacy_basis.profile,
                legacy_basis.memory_capable,
            )?;
        let required_memory_capable = recorded_memory_capable || legacy_basis.memory_capable;
        let migrated_memories = admit_sync_candidate_commit(
            code_checkout,
            &self.project_id,
            &tip,
            legacy_basis.profile.include_notes,
            required_memory_capable,
        )?;
        let _ = self.validate_sync_enrollment_and_profile(code_checkout, &tip, origin_machine)?;
        let include_memories = required_memory_capable || migrated_memories;
        if include_memories
            && let Some(recorded_commit) = recorded_basis_commit.as_deref()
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
        if include_memories {
            let (fetched, prefetched_admitted) = self
                .fetch_and_check_memory_revisions(code_checkout, remote, branch, &tip, None, true)
                .await?;
            *first_fetch = PrefetchedRemote::Fetched(fetched);
            *admitted = prefetched_admitted;
        }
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
            &tip,
            &tip,
            include_memories,
            include_memories,
            None,
            on_retirement,
            legacy_recovery
                .as_ref()
                .and_then(|(recovery, _, _)| recovery.confirmation.as_ref()),
            Some(&recorded_head_id),
            comparisons,
            |_meta| Ok(()),
            |outcome, _meta| {
                let rejected_tasks: Vec<&TaskSyncTaskResult> = outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|task| {
                        task.status != TaskSyncTaskStatus::Applied
                            && !task_hold_admitted(task, None)
                    })
                    .collect();
                if outcome.memory_partial || !rejected_tasks.is_empty() {
                    let reason = first_outcome_unapplied_reason(&outcome.memories, rejected_tasks);
                    bail!(
                        "legacy migration commit {tip} failed pre-CAS importer admission: {reason}"
                    );
                }
                atomic_sync_ref_tx_sync(
                    code_checkout,
                    &[
                        RefTxOp::Verify {
                            reference: legacy_ref,
                            oid: &tip,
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
    ) -> Result<(crate::ObjectId, Option<String>, bool)> {
        let now = Utc::now();
        let (recorded_head_id, head) = self
            .task_sync_folder_head(profile, now)?
            .filter(|(_, head)| {
                head.source.is_some() || !matches!(head.disk, crate::storage::FolderDisk::Unbound)
            })
            .context("import the committed data folder to enroll this host before syncing")?;
        let recorded_basis_commit =
            if matches!(head.disk, crate::storage::FolderDisk::Written { .. }) && !head.rewritten {
                self.read_store_at(now)?
                    .task_sync_folder_import_basis(&head)?
                    .map(|basis| basis.commit)
            } else {
                head.import_basis().map(|basis| basis.commit)
            };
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
            recorded_head_id,
            recorded_basis_commit,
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
        let retired =
            git::memory_fast_forward_retirements(repo, &self.project_id, previous_tip, incoming)?;
        if !retired.is_empty() {
            self.read_store_at(Utc::now())?
                .require_known_memory_retirements(&self.project_id, &retired)?;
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
            && unapplied_tasks_admitted(unapplied_tasks.iter(), confirming_holds)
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
        on_retirement: &impl Fn(&ImportOutcome),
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
            on_retirement,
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
        let unapplied_tasks = receipt
            .result
            .tasks
            .into_iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .collect::<Vec<_>>();
        if !receipt.memory_partial
            && unapplied_tasks_admitted(unapplied_tasks.iter(), confirming_holds)
        {
            return Ok(unapplied_tasks);
        }
        Err(format_unapplied_import_error(
            &receipt.memories,
            receipt.memory_partial,
            &unapplied_tasks,
        )?)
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
        on_retirement: &impl Fn(&ImportOutcome),
        held_tasks: &mut Vec<TaskSyncTaskResult>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Vec<WithheldKey>> {
        let now = Utc::now();
        let plan =
            self.plan_sync_ref_export(repo, sync_ref, sync_tip, profile, include_memories, now)?;
        let Some(planned) = plan.admitted else {
            return Ok(plan.withheld);
        };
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
        let confirming_holds = held_tasks
            .iter()
            .map(|task| task.task)
            .collect::<BTreeSet<_>>();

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
        #[cfg(test)]
        if let Some(hook) = super::task_sync_conflict::AFTER_EXPORT_CONFIRM_BEFORE_IMPORT
            .with(std::cell::Cell::take)
        {
            hook()?;
        }
        *held_tasks = self.import_sync_commit(
            repo,
            sync_ref,
            &new_commit,
            include_memories,
            on_retirement,
            Some(&confirming_holds),
            Some(&confirmation),
            comparisons,
            Some(verified_memory_tree),
        )?;
        remove_export_intent(common_git_dir, &self.project_id, branch)?;
        let _ = unpin_export_planned_commit(repo, &self.project_id, branch).await;
        Ok(plan.withheld)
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
        on_retirement: &impl Fn(&ImportOutcome),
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
        let read_memories = include_memories && memories_changed;
        let cached_bytes = if include_memories && !read_memories {
            incoming_memories_oid.as_ref().and_then(|oid| {
                verified_memory_tree
                    .as_ref()
                    .filter(|(cached_oid, _)| cached_oid == oid)
                    .map(|(_, bytes)| *bytes)
            })
        } else {
            None
        };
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
            on_retirement,
            None,
            None,
            comparisons,
            |meta| {
                // Run known snapshot-level Git checks BEFORE acquiring SQLite's
                // write lock so concurrent local writers do not wait on O(tree)
                // Git blob reads.
                if meta.structural_changes && meta.pre_tx_diverged {
                    admit_sync_candidate_commit(
                        repo,
                        &self.project_id,
                        incoming,
                        expected_include_notes,
                        local_memories,
                    )?;
                    full_admitted.set(true);
                    retirement_checked.set(true);
                } else if include_memories && (memories_changed || meta.has_task_removals) {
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
                // Fast-forward accepts valid remote commits whose only
                // unapplied tasks are local retained-planning holds
                // (`local_planning_unpublished` or `active_run`) so the ref
                // advances and SQLite records those holds atomically under the
                // retained-planning protocol.
                let fast_forward_rejected: Vec<&TaskSyncTaskResult> = unapplied_tasks
                    .iter()
                    .copied()
                    .filter(|task| {
                        !(task.status == TaskSyncTaskStatus::Held
                            && matches!(
                                task.reason.as_deref(),
                                Some("local_planning_unpublished" | "active_run")
                            ))
                    })
                    .collect();
                if outcome.memory_partial || !fast_forward_rejected.is_empty() {
                    let reason = first_outcome_unapplied_reason(
                        &outcome.memories,
                        fast_forward_rejected,
                    );
                    bail!(
                        "fast-forward candidate commit {incoming} failed pre-CAS admission: {reason}"
                    );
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
                    && (memories_changed || meta.has_task_removals)
                {
                    admit_memory_retirement_targets_in(repo, &self.project_id, incoming)?;
                }
                atomic_sync_ref_tx_sync(
                    repo,
                    &[RefTxOp::Update {
                        reference: sync_ref,
                        new_oid: incoming,
                        old_oid: previous_tip,
                    }],
                )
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
        let unapplied_tasks = receipt
            .result
            .tasks
            .into_iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .collect::<Vec<_>>();
        if !receipt.memory_partial
            && unapplied_tasks_admitted(unapplied_tasks.iter(), confirming_holds)
        {
            return Ok(unapplied_tasks);
        }
        Err(format_unapplied_import_error(
            &receipt.memories,
            receipt.memory_partial,
            &unapplied_tasks,
        )?)
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_and_publish_merge_commit(
        &self,
        repo: &Path,
        sync_ref: &str,
        expected_ref_tip: &str,
        candidate: &str,
        include_memories: bool,
        on_retirement: &impl Fn(&ImportOutcome),
        confirming_holds: Option<&BTreeSet<WorkId>>,
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> std::result::Result<Vec<TaskSyncTaskResult>, MergeDryRunFailure> {
        let candidate_memories_oid = if include_memories {
            Some(
                committed_memories_tree_oid_in(repo, candidate)
                    .map_err(MergeDryRunFailure::Other)?,
            )
        } else {
            None
        };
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
        let result = self.import_and_publish_merge_from_ref(
            repo,
            sync_ref,
            expected_ref_tip,
            candidate,
            include_memories,
            read_memories,
            cached_bytes,
            on_retirement,
            None,
            None,
            comparisons,
            |_meta| Ok(()),
            |outcome, _meta| {
                let rejected_tasks: Vec<&TaskSyncTaskResult> = outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|task| {
                        task.status != TaskSyncTaskStatus::Applied
                            && !task_hold_admitted(task, confirming_holds)
                    })
                    .collect();
                if outcome.memory_partial || !rejected_tasks.is_empty() {
                    direct_failure = !outcome.memory_partial
                        && rejected_tasks
                            .iter()
                            .all(|task| task.status == TaskSyncTaskStatus::Held);
                    let reason =
                        first_outcome_unapplied_reason(&outcome.memories, rejected_tasks);
                    bail!(
                        "merge candidate commit {candidate} failed pre-CAS importer admission: {reason}"
                    );
                }
                if let Err(err) = atomic_sync_ref_tx_sync(
                    repo,
                    &[RefTxOp::Update {
                        reference: sync_ref,
                        new_oid: candidate,
                        old_oid: expected_ref_tip,
                    }],
                )
                .context("advance the sync branch reference")
                {
                    direct_failure = true;
                    return Err(err);
                }
                Ok(())
            },
            Utc::now(),
        );
        match result {
            Ok((receipt, memory_bytes)) => {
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
        remote: &str,
        branch: &str,
        no_push: bool,
        sync_ref: &str,
        sync_tip: &mut String,
        incoming: &str,
        local_basis: &directory::FolderBasis,
        local_memories: bool,
        on_retirement: &impl Fn(&ImportOutcome),
        held_tasks: &[TaskSyncTaskResult],
        comparisons: Option<&mut TaskComparisonOutput>,
        verified_memory_tree: &mut Option<(Option<String>, u64)>,
    ) -> Result<Option<(bool, Vec<TaskSyncTaskResult>)>> {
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
        let incoming_basis = directory::committed_folder_basis_in(code_checkout, incoming)?
            .context("the fetched data commit has no project envelope")?;
        ensure!(
            incoming_basis.project_id == local_basis.project_id
                && incoming_basis.profile.include_notes == local_basis.profile.include_notes,
            "the fetched data commit belongs to a different project or uses a different notes profile"
        );
        let incoming_memories = incoming_basis.memory_capable;
        if local_memories != incoming_memories {
            for base_oid in &bases {
                ensure!(
                    !directory::committed_folder_basis_in(code_checkout, base_oid)?
                        .is_some_and(|basis| basis.memory_capable),
                    DROPPED_MEMORY_PROFILE
                );
            }
        }
        if base == *sync_tip {
            let unchanged =
                unchanged_held_tasks(code_checkout, sync_tip.as_str(), incoming, held_tasks)?;
            let imported_held = self.admit_and_publish_fast_forward_commit(
                code_checkout,
                sync_ref,
                sync_tip.as_str(),
                incoming,
                local_basis.profile.include_notes,
                local_memories,
                on_retirement,
                Some(&unchanged),
                comparisons,
                verified_memory_tree,
            )?;
            incoming.clone_into(sync_tip);
            return Ok(Some((incoming_memories, imported_held)));
        }

        let mut comparisons = comparisons;
        let imported_held = merge_divergent_ref(
            code_checkout,
            common_git_dir,
            remote,
            branch,
            no_push,
            sync_ref,
            sync_tip,
            incoming,
            local_basis,
            local_memories,
            incoming_memories,
            &|local_parent, incoming_parent, candidate| {
                self.require_sync_merge_memory_publication(
                    code_checkout,
                    local_parent,
                    incoming_parent,
                    candidate,
                )
            },
            &mut |expected_tip, candidate, include_memories| {
                let unchanged =
                    unchanged_held_tasks(code_checkout, expected_tip, candidate, held_tasks)
                        .map_err(MergeDryRunFailure::Other)?;
                self.admit_and_publish_merge_commit(
                    code_checkout,
                    sync_ref,
                    expected_tip,
                    candidate,
                    include_memories,
                    on_retirement,
                    Some(&unchanged),
                    comparisons.as_deref_mut(),
                    verified_memory_tree,
                )
            },
        )
        .await?;
        Ok(Some((local_memories || incoming_memories, imported_held)))
    }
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

fn format_unapplied_import_error(
    memories: &[KeyImportResult],
    memory_partial: bool,
    unapplied_tasks: &[TaskSyncTaskResult],
) -> Result<anyhow::Error> {
    let mut memory_issues = String::new();
    for result in memories {
        let (key, reason) = match result {
            KeyImportResult::Applied { .. } => continue,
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
    for task in unapplied_tasks {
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
    Ok(anyhow::anyhow!(
        "{unapplied}Resolve the listed issues. Rerun your original `engram task-sync sync` \
         invocation with all its options, including any `--no-push` and `--remote`."
    ))
}

fn classify_merge_admission_error(err: anyhow::Error) -> MergeDryRunFailure {
    if is_local_merge_contention_error(&err) {
        MergeDryRunFailure::HoldOnly(err)
    } else {
        MergeDryRunFailure::Other(err)
    }
}

enum MergeDryRunFailure {
    HoldOnly(anyhow::Error),
    Other(anyhow::Error),
}

/// Atomic hold check shared by post-import and pre-CAS merge admission:
/// `None` admits only `local_planning_unpublished`; `Some(allowed)` admits
/// `local_planning_unpublished | active_run` only for tasks in `allowed`.
fn task_hold_admitted(
    task: &TaskSyncTaskResult,
    confirming_holds: Option<&BTreeSet<WorkId>>,
) -> bool {
    task.status == TaskSyncTaskStatus::Held
        && match (confirming_holds, task.reason.as_deref()) {
            (None, Some("local_planning_unpublished")) => true,
            (Some(allowed), Some("local_planning_unpublished" | "active_run")) => {
                allowed.contains(&task.task)
            }
            _ => false,
        }
}

/// Shared post-import and pre-CAS merge hold admission predicate.
fn unapplied_tasks_admitted<'a>(
    unapplied_tasks: impl IntoIterator<Item = &'a TaskSyncTaskResult>,
    confirming_holds: Option<&BTreeSet<WorkId>>,
) -> bool {
    unapplied_tasks
        .into_iter()
        .all(|task| task_hold_admitted(task, confirming_holds))
}

fn first_outcome_unapplied_reason<'a>(
    memories: &[KeyImportResult],
    rejected_tasks: impl IntoIterator<Item = &'a TaskSyncTaskResult>,
) -> String {
    let first_memory = memories.iter().find_map(|result| match result {
        KeyImportResult::Applied { .. } => None,
        KeyImportResult::Refused { key, reason } => Some(format!("memory `{key}`: {reason}")),
        KeyImportResult::ConcurrentRetirement { key, remedy, .. } => {
            Some(format!("memory `{key}`: {remedy}"))
        }
    });
    let first_task = rejected_tasks.into_iter().next().and_then(|task| {
        match (task.reason.as_deref(), task.detail.as_deref()) {
            (Some(reason), Some(detail)) => Some(format!("{reason}: {detail}")),
            (Some(reason), None) => Some(reason.to_owned()),
            (None, Some(detail)) => Some(detail.to_owned()),
            (None, None) => None,
        }
    });
    first_memory
        .or(first_task)
        .unwrap_or_else(|| "invalid task or memory state".to_owned())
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
            before,
            after,
            "--",
            ".engram/tasks",
        ],
        crate::operation_time::MINIMUM,
        git::MAX_LISTING_BYTES,
    )?;
    let changed: BTreeSet<_> = std::str::from_utf8(&paths)?
        .split_terminator('\0')
        .collect();
    Ok(held
        .iter()
        .map(|row| row.task)
        .filter(|id| !changed.contains(format!(".engram/tasks/{}.json", id.0).as_str()))
        .collect())
}

async fn require_sync_git_version(repo: &Path) -> Result<()> {
    let bytes = ordinary::checked(
        git::command(repo, &["--version"]),
        "check Git version for sync",
    )
    .await?;
    parse_sync_git_version(&bytes)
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
        (Some(major), Some(minor)) => bail!(
            "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`), found Git {major}.{minor}; upgrade Git or merge the data branch manually"
        ),
        _ => bail!(
            "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`); could not determine Git version"
        ),
    }
}

async fn fetch(
    code_checkout: &Path,
    remote: &str,
    branch: &str,
    local_tip: &str,
) -> Result<Option<String>> {
    let remote_ref = format!("refs/heads/{branch}");
    let result = ordinary::run(
        ordinary::network(
            code_checkout,
            &[
                "ls-remote",
                "--exit-code",
                "--refs",
                "--",
                remote,
                &remote_ref,
            ],
        ),
        "observe the data branch",
    )
    .await?;
    if result.status.code() == Some(2) && result.stdout.is_empty() {
        return Ok(None);
    }
    ensure!(
        result.status.success(),
        "Git could not observe the configured data branch"
    );
    let row = std::str::from_utf8(&result.stdout)?.trim_end_matches(['\r', '\n']);
    let (oid, reference) = row
        .split_once('\t')
        .context("invalid Git remote data ref")?;
    ensure!(reference == remote_ref, "unexpected Git remote data ref");
    let incoming = ordinary::oid(oid.as_bytes())?;
    if local_tip != incoming {
        ordinary::checked(
            ordinary::network(
                code_checkout,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--no-write-fetch-head",
                    "--",
                    remote,
                    &incoming,
                ],
            ),
            "fetch the data commit",
        )
        .await?;
    }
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

#[allow(clippy::too_many_arguments)]
async fn merge_divergent_ref(
    code_checkout: &Path,
    common_git_dir: &Path,
    remote: &str,
    branch: &str,
    no_push: bool,
    sync_ref: &str,
    sync_tip: &mut String,
    incoming: &str,
    local_basis: &directory::FolderBasis,
    local_memories: bool,
    incoming_memories: bool,
    validate_merge_memories: &impl Fn(&str, &str, &str) -> Result<()>,
    admit_and_publish_merge: &mut impl FnMut(
        &str,
        &str,
        bool,
    ) -> std::result::Result<
        Vec<TaskSyncTaskResult>,
        MergeDryRunFailure,
    >,
) -> Result<Vec<TaskSyncTaskResult>> {
    require_sync_git_version(code_checkout).await?;
    let local = sync_tip.clone();
    let take_incoming_envelope = incoming_memories && !local_memories;
    // Pin the repository's shallow boundary ONCE and use the exact same
    // `IsolatedMergeEnv` ancestry view for pre-merge merge-base closure
    // bounding, `git merge-tree --write-tree`, and isolated conflict staging.
    let shallow_bytes = read_repo_shallow_bytes(common_git_dir)?;
    let staging_dir = branch_staging_dir(common_git_dir, &local_basis.project_id, branch)?;
    let merge_env = IsolatedMergeEnv::new(
        &staging_dir,
        common_git_dir,
        local.len(),
        shallow_bytes.as_deref(),
    )?;

    let env_bases = all_merge_bases_optional_in_env(&merge_env, &local, incoming).await?;
    ensure!(
        !env_bases.is_empty(),
        "Git merge-base --all returned no common data history in isolated merge environment"
    );
    let mut commits_to_bound = BTreeSet::new();
    commits_to_bound.insert(local.clone());
    commits_to_bound.insert(incoming.to_owned());
    let mut base_closure = Vec::new();
    let mut seen_bases = BTreeSet::new();
    for oid in env_bases {
        if commits_to_bound.insert(oid.clone()) {
            ensure!(
                commits_to_bound.len() <= MAX_RECURSIVE_MERGE_BASES,
                "divergent data history has too many merge bases to bound safely"
            );
        }
        if seen_bases.insert(oid.clone()) {
            base_closure.push(oid);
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
    for oid in &commits_to_bound {
        admit_tree_structure_and_bounds_in(code_checkout, oid, false)?;
    }

    let merge_tree_cmd = merge_env.command(
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            &local,
            incoming,
        ],
        true,
    )?;
    let tree_result = ordinary::run(
        merge_tree_cmd,
        "compute the exact divergent data merge tree",
    )
    .await?;
    drop(merge_env);
    if tree_result.status.code() == Some(129) {
        bail!(
            "divergent task-sync merge requires Git 2.43 or newer (`git merge-tree --write-tree` and `GIT_ATTR_SOURCE`); upgrade Git or merge the data branch manually and rerun sync"
        );
    }
    let mut parts = tree_result.stdout.split(|byte| *byte == 0);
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
        let admitted = admit_sync_candidate_commit(
            code_checkout,
            &local_basis.project_id,
            &merged_commit,
            local_basis.profile.include_notes,
            local_memories || incoming_memories,
        )
        .map_err(MergeDryRunFailure::Other)
        .and_then(|merged_memories| {
            let include_memories = merged_memories || local_memories || incoming_memories;
            if include_memories {
                validate_merge_memories(&local, incoming, &merged_commit)
                    .map_err(classify_merge_admission_error)?;
            }
            admit_and_publish_merge(&local, &merged_commit, include_memories)
        });
        match admitted {
            Ok(imported_held) => {
                *sync_tip = merged_commit;
                return Ok(imported_held);
            }
            Err(MergeDryRunFailure::HoldOnly(err)) => return Err(err),
            Err(MergeDryRunFailure::Other(validation_err)) => {
                admit_tree_structure_and_bounds_in(code_checkout, &merged_tree, true)?;
                let opened = open_isolated_conflict(
                    code_checkout,
                    common_git_dir,
                    &local_basis.project_id,
                    remote,
                    branch,
                    no_push,
                    sync_ref,
                    &local,
                    incoming,
                    local_basis.profile.include_notes,
                    local_memories || incoming_memories,
                    Vec::new(),
                    false,
                    shallow_bytes.as_deref(),
                )
                .await?;
                return Err(FolderGitConflict {
                    conflict_id: opened.state.conflict_id,
                    conflict_worktree: opened.state.conflict_worktree,
                    remote: opened.state.remote,
                    branch: opened.state.branch,
                    no_push: opened.state.no_push,
                    local_parent: opened.state.local_parent,
                    incoming_parent: opened.state.incoming_parent,
                    tasks: opened.tasks,
                    validation_detail: Some(format!("{validation_err:#}")),
                }
                .into());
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
        let admitted = admit_sync_candidate_commit(
            code_checkout,
            &local_basis.project_id,
            &merged_commit,
            local_basis.profile.include_notes,
            local_memories || incoming_memories,
        )
        .map_err(MergeDryRunFailure::Other)
        .and_then(|merged_memories| {
            let include_memories = merged_memories || local_memories || incoming_memories;
            if include_memories {
                validate_merge_memories(&local, incoming, &merged_commit)
                    .map_err(classify_merge_admission_error)?;
            }
            admit_and_publish_merge(&local, &merged_commit, include_memories)
        });
        match admitted {
            Ok(imported_held) => {
                *sync_tip = merged_commit;
                return Ok(imported_held);
            }
            Err(MergeDryRunFailure::HoldOnly(err)) => return Err(err),
            Err(MergeDryRunFailure::Other(validation_err)) => {
                admit_tree_structure_and_bounds_in(code_checkout, &merged_tree, true)?;
                let opened = open_isolated_conflict(
                    code_checkout,
                    common_git_dir,
                    &local_basis.project_id,
                    remote,
                    branch,
                    no_push,
                    sync_ref,
                    &local,
                    incoming,
                    local_basis.profile.include_notes,
                    local_memories || incoming_memories,
                    vec![".engram/project.json".to_owned()],
                    false,
                    shallow_bytes.as_deref(),
                )
                .await?;
                return Err(FolderGitConflict {
                    conflict_id: opened.state.conflict_id,
                    conflict_worktree: opened.state.conflict_worktree,
                    remote: opened.state.remote,
                    branch: opened.state.branch,
                    no_push: opened.state.no_push,
                    local_parent: opened.state.local_parent,
                    incoming_parent: opened.state.incoming_parent,
                    tasks: opened.tasks,
                    validation_detail: Some(format!("{validation_err:#}")),
                }
                .into());
            }
        }
    }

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
        remote,
        branch,
        no_push,
        sync_ref,
        &local,
        incoming,
        local_basis.profile.include_notes,
        local_memories || incoming_memories,
        conflicted_paths,
        true,
        shallow_bytes.as_deref(),
    )
    .await?;
    Err(FolderGitConflict {
        conflict_id: opened.state.conflict_id,
        conflict_worktree: opened.state.conflict_worktree,
        remote: opened.state.remote,
        branch: opened.state.branch,
        no_push: opened.state.no_push,
        local_parent: opened.state.local_parent,
        incoming_parent: opened.state.incoming_parent,
        tasks: opened.tasks,
        validation_detail: None,
    }
    .into())
}

fn is_retryable_push_rejection(text: &str, spec: &str) -> bool {
    let rejection = format!("!\t{spec}\t");
    text.lines().any(|line| {
        line.strip_prefix(rejection.as_str()).is_some_and(|reason| {
            matches!(
                reason,
                "[rejected] (fetch first)"
                    | "[rejected] (non-fast-forward)"
                    | "[remote rejected] (failed to update ref)"
            )
        })
    })
}

async fn push(code_checkout: &Path, remote: &str, branch: &str, local: &str) -> Result<bool> {
    let remote_ref = format!("refs/heads/{branch}");
    let spec = format!("{local}:{remote_ref}");
    let output = ordinary::run(
        ordinary::network(
            code_checkout,
            &[
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                remote,
                &spec,
            ],
        ),
        "push the data branch",
    )
    .await?;
    if output.status.success() {
        return Ok(true);
    }
    let text = std::str::from_utf8(&output.stdout)?;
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
        AFTER_EXPORT_CONFIRM_BEFORE_IMPORT, BEFORE_DIVERGENT_MERGE_ADMIT, BEFORE_EXPORT_PUBLISH,
        BEFORE_REF_IMPORT_SQLITE_LOCK,
    };
    use crate::work_service::task_sync_folder_counts::{Exchange, run};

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
        let mut command = ordinary::network(dir, args);
        command
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("absent-global-config"));
        sync_runtime()
            .block_on(ordinary::checked_unbounded(command, "push test fixture"))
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

    fn setup_sync_exchange() -> (Exchange, PathBuf, PathBuf) {
        let exchange = Exchange::new(2);
        let code = exchange.data().code_checkout.clone();
        let marker = code.join(".engram-project");
        std::fs::write(&marker, &exchange.tree.project.project_id.0).unwrap();
        let remote = code.parent().unwrap().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        run(&remote, &["init", "--bare"]);
        let remote_arg = git::plain_path(&remote).unwrap();
        run(
            &code,
            &["remote", "add", "origin", remote_arg.to_str().unwrap()],
        );
        git_push(
            &exchange.checkout,
            &["push", "origin", "HEAD:refs/heads/engram-data"],
        );
        (exchange, marker, remote)
    }

    fn sync_options() -> FolderSyncOptions<'static> {
        FolderSyncOptions {
            remote: "origin",
            branch: "engram-data",
            origin_machine: None,
            no_push: true,
            include_memories: false,
            conflict_action: SyncConflictAction::None,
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
        let (exchange, marker, remote) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
    fn sync_conflict_isolated_text_resolution_validation_and_resume() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();
        let (_, common_dir) =
            resolve_sync_repository(&marker, &exchange.tree.project.project_id).unwrap();

        // Migrate first.
        sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();

        // Remote updates task 0; local also updates task 0 -> genuine conflict.
        let task0_blob = git_text(
            &code,
            &["show", &format!("{seed}:.engram/tasks/{}.json", ids[0].0)],
        );
        let mut peer_doc: crate::task_sync::TaskDocument =
            crate::task_sync::parse(task0_blob.as_bytes()).unwrap();
        peer_doc.title = "Peer resolved candidate".into();
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_doc).unwrap()),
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
        assert!(format!("{blocked:#}").contains(&conflict_id));

        // Attempting `--resolve-conflict` while conflict markers remain refuses
        // and preserves the isolated worktree.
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
        assert!(
            format!("{marker_err:#}").contains("conflict markers"),
            "got: {marker_err:#}"
        );
        assert!(conflict_wt.is_dir());

        // Agent edits the task file directly in the isolated worktree (no manual git commit).
        let mut resolved_doc = peer_doc;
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

        resolve_opts.no_push = false;
        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &resolve_opts, |_| {}),
            )
            .unwrap();
        assert!(receipt.pushed);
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

        // Follow-up ordinary sync succeeds cleanly.
        let followup = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        assert_eq!(followup.local_head, receipt.local_head);
    }

    #[test]
    fn sync_conflict_resumes_from_write_ahead_intent_after_post_cas_crash_preserving_later_edits() {
        for add_later_edit in [false, true] {
            let (exchange, marker, _) = setup_sync_exchange();
            let code = exchange.data().code_checkout.clone();
            let ids = exchange.ids();
            let seed = exchange.data().head_commit().unwrap().to_owned();
            let (_, common_dir) =
                resolve_sync_repository(&marker, &exchange.tree.project.project_id).unwrap();

            sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap();

            let task0_blob = git_text(
                &code,
                &["show", &format!("{seed}:.engram/tasks/{}.json", ids[0].0)],
            );
            let mut peer_doc: crate::task_sync::TaskDocument =
                crate::task_sync::parse(task0_blob.as_bytes()).unwrap();
            peer_doc.title = "Peer crash test".into();
            let mut remote_paths = std::collections::BTreeMap::new();
            remote_paths.insert(
                format!("tasks/{}.json", ids[0].0),
                Some(crate::task_sync::pretty(&peer_doc).unwrap()),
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
                    "Peer crash edit",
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
            assert_eq!(resumed.local_head, published_oid);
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
        for mode in [
            AbortConflictMode::RefuseIfEdited,
            AbortConflictMode::KeepFiles,
            AbortConflictMode::DiscardEdits,
        ] {
            let (exchange, marker, _) = setup_sync_exchange();
            let code = exchange.data().code_checkout.clone();
            let ids = exchange.ids();
            let seed = exchange.data().head_commit().unwrap().to_owned();
            let (_, common_dir) =
                resolve_sync_repository(&marker, &exchange.tree.project.project_id).unwrap();

            sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &sync_options(), |_| {}),
                )
                .unwrap();

            let task0_blob = git_text(
                &code,
                &["show", &format!("{seed}:.engram/tasks/{}.json", ids[0].0)],
            );
            let mut peer_doc: crate::task_sync::TaskDocument =
                crate::task_sync::parse(task0_blob.as_bytes()).unwrap();
            peer_doc.title = "Peer abort test".into();
            let mut remote_paths = std::collections::BTreeMap::new();
            remote_paths.insert(
                format!("tasks/{}.json", ids[0].0),
                Some(crate::task_sync::pretty(&peer_doc).unwrap()),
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
                    "Peer abort edit",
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

            let mut abort_opts = sync_options();
            abort_opts.conflict_action = SyncConflictAction::Abort {
                id: &conflict_id,
                mode,
            };
            let result = sync_runtime().block_on(exchange.a.service.sync_task_folder(
                &marker,
                &abort_opts,
                |_| {},
            ));
            match mode {
                AbortConflictMode::RefuseIfEdited => {
                    let error = result.unwrap_err();
                    assert!(format!("{error:#}").contains("--keep-files"));
                    assert!(conflict_wt.is_dir());
                }
                AbortConflictMode::KeepFiles => {
                    let receipt = result.unwrap();
                    assert!(receipt.conflict_notice.is_some());
                    assert!(conflict_wt.is_dir());
                    assert_eq!(
                        std::fs::read(&task0_file).unwrap(),
                        b"{\"agent\":\"in-progress edit\"}\n"
                    );
                }
                AbortConflictMode::DiscardEdits => {
                    let receipt = result.unwrap();
                    assert!(receipt.conflict_notice.is_none());
                    assert!(!conflict_wt.exists());
                }
            }
        }
    }

    #[test]
    fn sync_ref_cas_refuses_competing_ref_advance() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

        sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
        let (exchange, marker, remote) = setup_sync_exchange();
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();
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
                    &exchange2.data().code_checkout,
                    "refs/engram/data/engram-data"
                ))
                .unwrap()
                .is_none(),
            "failed migration must not create sync ref"
        );
    }

    #[test]
    fn sync_divergent_merge_preserves_criss_cross_revert_via_virtual_base() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();
        let (_, common_dir) =
            resolve_sync_repository(&marker, &exchange.tree.project.project_id).unwrap();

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
        assert!(parse_sync_git_version(b"git version 2.42.9\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.40.0\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.39.9\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.38.0\n").is_err());
        assert!(parse_sync_git_version(b"git version 2.31.0\n").is_err());
        assert!(parse_sync_git_version(b"unexpected").is_err());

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
        let (exchange, marker, remote) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();

        // Migrate cleanly first.
        sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();

        // First local edit: inject a simulated crash right after CAS `update-ref`
        // and before SQLite confirmation.
        exchange.a.rename(&ids[..1], "first edit before crash");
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
    }

    #[test]
    fn sync_ref_export_refuses_added_path_excluded_by_committed_gitignore() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
    fn sync_divergent_merge_cycle_refuses_before_cas_and_opens_editable_conflict() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

        // Migrate cleanly.
        sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();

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

        let err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err.downcast_ref::<FolderGitConflict>().unwrap_or_else(|| {
            panic!("expected FolderGitConflict for post-merge graph cycle, got: {err:#}")
        });
        let conflict_id = conflict.conflict_id().to_owned();
        let conflict_wt = conflict.conflict_worktree().to_path_buf();
        let local_parent = conflict.local_parent().to_owned();
        // CAS must NOT have advanced `refs/engram/data/engram-data` to the invalid cycle.
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_parent
        );
        assert!(conflict_wt.is_dir());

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
    }

    #[test]
    fn sync_conflict_resolve_refuses_malformed_evidence_and_policy_markers_before_cas() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
        let (exchange, marker, remote) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();

        sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();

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
        let code = exchange.data().code_checkout.clone();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let seed = exchange.data().head_commit().unwrap().to_owned();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // First sync migrates and establishes `refs/engram/data/engram-data`.
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Sync initial state so `refs/engram/data/engram-data` exists.
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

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
    fn sync_conflict_opening_interruption_preserves_pin_refuses_resolve_and_allows_abort() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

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

        // Inject a crash right after `Opening` is persisted and the directory is created.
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
        assert!(format!("{open_err:#}").contains("simulated crash during conflict opening"));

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
        let code = exchange.data().code_checkout.clone();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");

        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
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
            parent_oid: initial.local_head.clone(),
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
        assert_eq!(recovered.local_head, initial.local_head);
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Enable memory profile on this branch via an initial memory sync.
        let mut init_mem_opts = sync_options();
        init_mem_opts.include_memories = true;
        init_mem_opts.no_push = false;
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &init_mem_opts, |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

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
    fn sync_conflict_resolve_refuses_active_run_held_task_before_cas() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Local claims ids[1] (active run) and publishes the claim first.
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

        // Peer edits both ids[0] (conflicting with local) and ids[1] (held by
        // local's active claim).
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
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
        let conflict = err
            .downcast_ref::<FolderGitConflict>()
            .unwrap_or_else(|| panic!("expected isolated conflict, got: {err:#}"));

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
            format!("{resolve_err:#}").contains("active_run"),
            "expected pre-CAS active_run refusal, got: {resolve_err:#}"
        );
        // `sync_ref` MUST NOT advance on the rejected resolution!
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before_resolve
        );

        // Once the local claim is released, `--resolve-conflict` publishes and
        // imports cleanly.
        exchange.a.release(&claim, Utc::now());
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
    fn sync_fast_forward_refuses_deleted_task_referenced_by_unchanged_active_memory() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Enable memory profile on this branch.
        let mut init_mem_opts = sync_options();
        init_mem_opts.include_memories = true;
        init_mem_opts.no_push = false;
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &init_mem_opts, |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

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
    fn sync_legacy_descendant_adoption_refuses_before_cas_when_sqlite_cannot_import() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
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
        let legacy_data = exchange.data();
        run(&code, &["update-ref", "refs/heads/engram-data", &base_tip]);
        run(&legacy_data.checkout, &["reset", "--hard", &base_tip]);

        // Advance `refs/heads/engram-data` cleanly to a descendant modifying
        // locally claimed `ids[1]`.
        let mut legacy_task1 = read_task_doc(&code, &base_tip, ids[1]);
        legacy_task1.title = "Legacy edit on claimed task1".into();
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
        run(&legacy_data.checkout, &["reset", "--hard", &legacy_tip]);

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
        let code = exchange.data().code_checkout.clone();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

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

        // Peer edits both ids[0] (conflict with local) and ids[1].
        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer updated task1".into();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap();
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
            parent_oid: initial.local_head.clone(),
            planned_commit_oid: initial.local_head.clone(),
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
        assert_ne!(recovered.local_head, initial.local_head);
        assert_eq!(
            read_task_doc(&code, &recovered.local_head, ids[0]).title,
            exchange.a.title(ids[0])
        );
    }

    #[test]
    fn sync_conflict_resolve_refuses_local_unpublished_hold_before_cas() {
        let exchange = Exchange::new(3);
        let code = exchange.data().code_checkout.clone();
        let marker = code.join(".engram-project");
        std::fs::write(&marker, &exchange.tree.project.project_id.0).unwrap();
        let remote = code.parent().unwrap().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        run(&remote, &["init", "--bare"]);
        let remote_arg = git::plain_path(&remote).unwrap();
        run(
            &code,
            &["remote", "add", "origin", remote_arg.to_str().unwrap()],
        );
        git_push(
            &exchange.checkout,
            &["push", "origin", "HEAD:refs/heads/engram-data"],
        );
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
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer held task1".into();
        peer_task1.prerequisites = vec![ids[2]];
        let mut hold_paths = std::collections::BTreeMap::new();
        hold_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&peer_task1).unwrap()),
        );
        let hold_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &hold_paths,
            ))
            .unwrap();
        let peer_hold_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &hold_tree,
                &[base_tip.as_str()],
                "peer updates task1 to depend on task2",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_hold_tip}:refs/heads/engram-data"),
            ],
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
        let mut peer_task0 = read_task_doc(&code, &peer_hold_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_hold_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[peer_hold_tip.as_str()],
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
        let mut resolved_task0 = read_task_doc(&code, &peer_hold_tip, ids[0]);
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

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
        assert_ne!(exported_tip, initial.local_head);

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

    #[test]
    fn sync_conflict_resolve_validates_remote_before_publishing() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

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

        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0".into();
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
                "peer conflict",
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

        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();

        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);
        let mut bad_opts = sync_options();
        bad_opts.remote = "nonexistent-remote";
        bad_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let bad_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &bad_opts, |_| {}),
            )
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

        // Retrying with the valid remote resolves cleanly.
        let mut good_opts = sync_options();
        good_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let resolved = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &good_opts, |_| {}),
            )
            .unwrap();
        assert_ne!(resolved.local_head, local_before);
    }

    #[test]
    fn sync_conflict_recovery_after_sqlite_commit_before_cleanup_task_only() {
        for retry_with_resolve in [false, true] {
            let (exchange, marker, _) = setup_sync_exchange();
            let code = exchange.data().code_checkout.clone();
            let common_dir = code.join(".git");
            let ids = exchange.ids();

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

            let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
            peer_task0.title = "Peer conflicting task0".into();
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
                    "peer conflict",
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

            let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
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

            // Both plain sync AND `--resolve-conflict` must recover cleanly
            // without wedging on `same_tip` with a `before_commit` hook.
            let retry_opts = if retry_with_resolve {
                resolve_opts
            } else {
                sync_options()
            };
            let recovered = sync_runtime()
                .block_on(
                    exchange
                        .a
                        .service
                        .sync_task_folder(&marker, &retry_opts, |_| {}),
                )
                .unwrap();
            assert_eq!(recovered.local_head, published_tip);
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

        // Add a second remote `upstream` pointing to a separate bare repo.
        let upstream = code.parent().unwrap().join("upstream.git");
        std::fs::create_dir_all(&upstream).unwrap();
        run(&upstream, &["init", "--bare"]);
        let upstream_arg = git::plain_path(&upstream).unwrap();
        run(
            &code,
            &["remote", "add", "upstream", upstream_arg.to_str().unwrap()],
        );
        git_push(
            &exchange.checkout,
            &["push", "upstream", "HEAD:refs/heads/engram-data"],
        );

        let mut push_upstream = sync_options();
        push_upstream.remote = "upstream";
        push_upstream.no_push = false;
        let initial = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_upstream, |_| {}),
            )
            .unwrap();
        let base_tip = initial.local_head;

        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Upstream peer conflict task0".into();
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
                "upstream peer conflict",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "upstream",
                &format!("{peer_tip}:refs/heads/engram-data"),
            ],
        );

        // Open conflict with `--remote upstream --no-push`.
        exchange.a.rename(&ids[..1], "Local conflicting task0");
        let mut open_opts = sync_options();
        open_opts.remote = "upstream";
        open_opts.no_push = true;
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
            msg.contains("--remote upstream") && msg.contains("--no-push"),
            "printed recovery command must preserve --remote and --no-push, got: {msg}"
        );

        let mut resolved_task0 = read_task_doc(&code, &base_tip, ids[0]);
        resolved_task0.title = "Resolved upstream task0".into();
        std::fs::write(
            conflict
                .conflict_worktree()
                .join(format!(".engram/tasks/{}.json", ids[0].0)),
            crate::task_sync::pretty(&resolved_task0).unwrap(),
        )
        .unwrap();
        let local_before = git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]);

        // 1. Attempting resolution against `origin` (wrong remote) must fail closed before CAS.
        let mut wrong_remote = sync_options();
        wrong_remote.remote = "origin";
        wrong_remote.no_push = true;
        wrong_remote.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let remote_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &wrong_remote, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{remote_err:#}").contains("bound to remote upstream"),
            "expected bound-remote refusal, got: {remote_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before
        );

        // 2. Attempting resolution against `upstream` while dropping `--no-push` must fail closed before CAS.
        let mut drop_no_push = sync_options();
        drop_no_push.remote = "upstream";
        drop_no_push.no_push = false;
        drop_no_push.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
        let nopush_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &drop_no_push, |_| {}),
            )
            .unwrap_err();
        assert!(
            format!("{nopush_err:#}").contains("--no-push"),
            "expected --no-push preservation refusal, got: {nopush_err:#}"
        );
        assert_eq!(
            git_text(&code, &["rev-parse", "refs/engram/data/engram-data"]),
            local_before
        );

        // 2.5. If an unpublished legacy commit appears on `refs/heads/engram-data`
        // while the conflict is open, `--resolve-conflict` must refuse before CAS
        // rather than publishing a merge that omits the legacy work.
        let mut legacy_extra_task1 = read_task_doc(&code, &local_before, ids[1]);
        legacy_extra_task1.title = "Unpublished legacy edit during conflict".into();
        let mut legacy_extra_paths = std::collections::BTreeMap::new();
        legacy_extra_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&legacy_extra_task1).unwrap()),
        );
        let legacy_extra_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_before),
                &legacy_extra_paths,
            ))
            .unwrap();
        let legacy_extra_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &legacy_extra_tree,
                &[local_before.as_str()],
                "unpublished legacy commit while conflict open",
            ))
            .unwrap();
        run(
            &exchange.checkout,
            &["reset", "--hard", legacy_extra_tip.as_str()],
        );
        let mut exact_opts = sync_options();
        exact_opts.remote = "upstream";
        exact_opts.no_push = true;
        exact_opts.conflict_action = SyncConflictAction::Resolve(conflict.conflict_id());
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

        // 3. Resolving with matching `--remote upstream --no-push` succeeds without pushing.
        let receipt = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &exact_opts, |_| {}),
            )
            .unwrap();
        assert!(!receipt.pushed);
        assert_ne!(receipt.local_head, local_before);

        // 4. Verify shell quoting of metacharacters (`$`, ASCII and typographic
        // apostrophes, leading `@` splatting, leading/embedded U+200D ZWJ,
        // U+00A0 NBSP, and consecutive spaces) survives CLI refusal rendering
        // (`terminal_error_line`) and round-trips cleanly through the host
        // shell to a native executable (`git rev-parse --sq-quote`), plus
        // custom branch formatting and post-CAS/offline-fetch persistence of
        // `--no-push`.
        for (raw_branch, expected_sq) in [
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
        ] {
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
            #[cfg(windows)]
            let round_trip = {
                let output = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!("git rev-parse --sq-quote {rendered}"),
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "PowerShell failed to pass {rendered} to git: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8(output.stdout).unwrap()
            };
            #[cfg(not(windows))]
            let round_trip = {
                let output = std::process::Command::new("sh")
                    .args(["-c", &format!("git rev-parse --sq-quote {rendered}")])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "sh failed to pass {rendered} to git: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8(output.stdout).unwrap()
            };
            assert_eq!(
                round_trip.trim_end_matches(['\r', '\n']),
                expected_sq,
                "rendered shell literal {rendered} must round-trip exact branch {raw_branch:?} to native git"
            );
        }
        let quoted = format_resolve_conflict_command("cid-1", "origin", "topic$team", true);
        assert!(
            quoted.contains("--branch 'topic$team'") && quoted.contains("--no-push"),
            "expected shell-quoted branch and --no-push, got: {quoted}"
        );
        let quoted_abort = format_abort_conflict_command("cid-1", "topic$team", false);
        assert!(
            quoted_abort.contains("--branch 'topic$team'") && quoted_abort.contains("--keep-files"),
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
        custom_task0.title = "Peer custom-data conflict".into();
        let mut custom_paths = std::collections::BTreeMap::new();
        custom_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&custom_task0).unwrap()),
        );
        let custom_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&receipt.local_head),
                &custom_paths,
            ))
            .unwrap();
        let custom_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &custom_tree,
                &[receipt.local_head.as_str()],
                "peer custom-data edit",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "upstream",
                &format!("{custom_tip}:refs/heads/custom-data"),
            ],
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
            msg2.contains("--remote upstream") && msg2.contains("--branch custom-data"),
            "expected custom remote and branch in message, got: {msg2}"
        );
        let mut resolved2 = read_task_doc(&code, &receipt.local_head, ids[0]);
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
                && refused_text.contains("--remote upstream")
                && refused_text.contains("--branch custom-data"),
            "expected persisted --no-push refusal with full recovery command, got: {refused_text}"
        );
        // Remote `upstream` custom-data must still be at `custom_tip` (not pushed!).
        let upstream_tip = git_text(&upstream, &["rev-parse", "refs/heads/custom-data"]);
        assert_eq!(upstream_tip, custom_tip);

        // Simulate offline remote AFTER SQLite import finishes during recovery:
        // `fetch` fails, so the durable `--no-push` conflict record MUST remain
        // on disk until a prepare-only invocation completes cleanly!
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
        // SQLite MUST already hold the imported resolved title before restoring
        // remote connectivity, proving recovery imported first and failed later
        // during remote fetch while keeping the durable `--no-push` record!
        assert_eq!(exchange.a.title(ids[0]), "Resolved custom-data task0");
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let ids = exchange.ids();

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
        let initial_tip = initial.local_head.clone();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };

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
        assert_ne!(confirmed.local_head, initial.local_head);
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

    #[test]
    fn sync_divergent_merge_fences_concurrent_claim_before_cas() {
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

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

        // Peer edits `ids[1]` on remote; local edits `ids[0]` so `merge-tree`
        // produces a clean divergent auto-merge commit touching `ids[1]`.
        let mut peer_task1 = read_task_doc(&code, &base_tip, ids[1]);
        peer_task1.title = "Peer divergent update on task1".into();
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
        let claim_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<crate::WorkClaim>));
        let claim_holder = claim_slot.clone();
        let db_for_claim = exchange.a.database().to_path_buf();
        let held_id = ids[1];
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

        let hold_err = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &sync_options(), |_| {}),
            )
            .unwrap_err();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();

        // 1. Enable memory profile and publish a shared base revision `rev1` of
        // key `shared-fork-key` on both local and remote.
        let mut init_mem = sync_options();
        init_mem.include_memories = true;
        init_mem.no_push = false;
        let mem_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &init_mem, |_| {}),
            )
            .unwrap()
            .local_head;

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        // 1. Enable memory profile on this branch.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;
        let base_tip = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap()
            .local_head;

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        // 1. Enable memory profile and publish active memory `retire-race-key`
        // at `rev1` so local SQLite knows `rev1`.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;
        let mem_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap()
            .local_head;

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
        let base_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&mem_base),
                &base_paths,
            ))
            .unwrap();
        let shared_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &base_tree,
                &[mem_base.as_str()],
                "publish retire-race-key rev1",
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
        let mut peer_task0 = read_task_doc(&code, &shared_tip, ids[0]);
        peer_task0.title = "Peer conflicting task0 for retirement check".into();
        let mut peer_paths = std::collections::BTreeMap::new();
        peer_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_task0).unwrap()),
        );
        let peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&shared_tip),
                &peer_paths,
            ))
            .unwrap();
        let peer_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_tree,
                &[shared_tip.as_str()],
                "peer edits task0",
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
        let remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_tip),
                &remote_paths,
            ))
            .unwrap();
        let remote_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tree,
                &[peer_tip.as_str()],
                "remote appends unseen rev2 on retire-race-key and unrelated key",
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

        // 4. Resolve `ids[0]` AND retire `retire-race-key` (tombstone) in the
        // isolated conflict directory. Both original-parent checks would pass
        // because local SQLite knows `rev1`, but the fetched divergent tip
        // holds unseen `rev2_id`.
        let mut resolved_task0 = read_task_doc(&code, &shared_tip, ids[0]);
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
        let peer_ff_retire_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &peer_ff_retire_paths,
            ))
            .unwrap();
        let peer_ff_retire_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_ff_retire_tree,
                &[resolved.local_head.as_str()],
                "peer retires unrelated-peer-key",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_ff_retire_tip}:refs/heads/engram-data"),
            ],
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
        let peer_div_retire_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_ff_retire_tip),
                &peer_div_retire_paths,
            ))
            .unwrap();
        let peer_div_retire_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_div_retire_tree,
                &[peer_ff_retire_tip.as_str()],
                "peer retires retire-race-key",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_div_retire_tip}:refs/heads/engram-data"),
            ],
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
        let tomb_base_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&div_retired.local_head),
                &tomb_base_paths,
            ))
            .unwrap();
        let tomb_base_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &tomb_base_tree,
                &[div_retired.local_head.as_str()],
                "publish concurrent-tomb-key active",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{tomb_base_tip}:refs/heads/engram-data"),
            ],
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
        peer_c2_task0.title = "Peer conflict2 task0".into();
        let mut peer_c2_paths = std::collections::BTreeMap::new();
        peer_c2_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&peer_c2_task0).unwrap()),
        );
        let peer_c2_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&tomb_base_tip),
                &peer_c2_paths,
            ))
            .unwrap();
        let peer_c2_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &peer_c2_tree,
                &[tomb_base_tip.as_str()],
                "peer edits task0 for tombstone conflict",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{peer_c2_tip}:refs/heads/engram-data"),
            ],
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
        let remote_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&peer_c2_tip),
                &remote_tomb_paths,
            ))
            .unwrap();
        let remote_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tomb_tree,
                &[peer_c2_tip.as_str()],
                "peer retires concurrent-tomb-key while conflict2 is open",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tomb_tip}:refs/heads/engram-data"),
            ],
        );

        // 7a: Resolve `ids[0]` AND write a DIFFERENT local tombstone for
        // `concurrent-tomb-key`; `--resolve-conflict` MUST refuse BEFORE CAS!
        let mut resolved_c2_task0 = read_task_doc(&code, &tomb_base_tip, ids[0]);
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let ids = exchange.ids();
        let project_id = exchange.tree.project.project_id.clone();

        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let base_tip = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap()
            .local_head;

        // Set up a genuine task conflict on `ids[0]`.
        let mut peer_task0 = read_task_doc(&code, &base_tip, ids[0]);
        peer_task0.title = "Peer task0 for ignore check".into();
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
                "peer edits task0 for ignore check",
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
        std::fs::write(&info_exclude, "/.engram-conflicts/\n").unwrap();
        let conflicts_dir = code.join(CONFLICTS_DIR_NAME);
        std::fs::create_dir_all(&conflicts_dir).unwrap();
        let inner_gitignore = conflicts_dir.join(".gitignore");
        for permissive in ["", "*.tmp\n", "*\n!*.json\n", "*\r\r\n", "*\r"] {
            std::fs::write(&inner_gitignore, permissive).unwrap();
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
                "expected refusal for permissive inner .gitignore ({permissive:?}), got: {permissive_text}"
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
        }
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

        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let legacy_data = exchange.data().checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();

        // Enable memory profile and publish `mig-tomb-key` active on both local and remote.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;
        let mem_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap()
            .local_head;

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
        let base_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&mem_base),
                &base_paths,
            ))
            .unwrap();
        let base_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &base_tree,
                &[mem_base.as_str()],
                "publish mig-tomb-key active",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{base_tip}:refs/heads/engram-data"),
            ],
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
        let local_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &local_tomb_paths,
            ))
            .unwrap();
        let local_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &local_tomb_tree,
                &[base_tip.as_str()],
                "legacy local tombstone",
            ))
            .unwrap();
        run(&legacy_data, &["reset", "--hard", &local_tomb_tip]);

        let mut remote_tomb_paths = std::collections::BTreeMap::new();
        remote_tomb_paths.insert(
            "memories/mig-tomb-key/head.json".to_owned(),
            Some(
                serde_json::to_vec_pretty(&make_tomb("peer/remote", "remote peer forget")).unwrap(),
            ),
        );
        remote_tomb_paths.insert(format!("memories/mig-tomb-key/{rev_id}.json"), None);
        let remote_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &remote_tomb_paths,
            ))
            .unwrap();
        let remote_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tomb_tree,
                &[base_tip.as_str()],
                "remote peer tombstone",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tomb_tip}:refs/heads/engram-data"),
            ],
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
        let fork_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &fork_paths,
            ))
            .unwrap();
        let fork_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &fork_tree,
                &[base_tip.as_str()],
                "legacy commit incompatible with local SQLite memory",
            ))
            .unwrap();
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
        let dropped_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&enrolled_tomb_tip),
                &dropped_tomb_paths,
            ))
            .unwrap();
        let dropped_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &dropped_tomb_tree,
                &[enrolled_tomb_tip.as_str()],
                "legacy successor dropping permanent tombstone",
            ))
            .unwrap();
        // Delete the remote branch on `origin` so the refusal below can ONLY
        // come from comparing `dropped_tomb_tip` against SQLite's recorded
        // committed basis (not from `fetch_and_check_memory_revisions`).
        git_push(&code, &["push", "origin", ":refs/heads/engram-data"]);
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
        let (exchange2, marker2, _) = setup_sync_exchange();
        let code2 = exchange2.data().code_checkout.clone();
        let legacy_data2 = exchange2.data().checkout.clone();
        let project_id2 = exchange2.tree.project.project_id.clone();
        let seed2 = exchange2.data().head_commit().unwrap().to_owned();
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
        let legacy_wt_after_mig =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        assert!(
            directory::FolderWrite::pending(&legacy_wt_after_mig, Some(&owner_after))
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
        let legacy_wt_after_adopt1 =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        assert!(
            directory::FolderWrite::pending(&legacy_wt_after_adopt1, Some(&owner_after))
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
        let legacy_wt_after =
            DataWorktree::observe_project(&marker2, &project_id2, "engram-data").unwrap();
        assert!(
            directory::FolderWrite::pending(&legacy_wt_after, Some(&owner_after))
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

        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();
        let peer_b = open_peer_service(
            code.parent().unwrap(),
            &project_id,
            "peer-b-losing-parent",
            &exchange.data(),
        );
        let peer_c = open_peer_service(
            code.parent().unwrap(),
            &project_id,
            "peer-c-losing-parent",
            &exchange.data(),
        );
        let peer_d = open_peer_service(
            code.parent().unwrap(),
            &project_id,
            "peer-d-unrelated-merge",
            &exchange.data(),
        );

        // 1. Seed `reconcile-tomb-key` active on both local and remote.
        let mut mem_opts = sync_options();
        mem_opts.include_memories = true;
        mem_opts.no_push = false;
        let mem_base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &mem_opts, |_| {}),
            )
            .unwrap()
            .local_head;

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
        let base_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&mem_base),
                &base_paths,
            ))
            .unwrap();
        let base_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &base_tree,
                &[mem_base.as_str()],
                "publish reconcile-tomb-key active",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{base_tip}:refs/heads/engram-data"),
            ],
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
        let remote_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &remote_tomb_paths,
            ))
            .unwrap();
        let remote_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tomb_tree,
                &[base_tip.as_str()],
                "peer competing tombstone",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{remote_tomb_tip}:refs/heads/engram-data"),
            ],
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
        let forged_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &forged_paths,
            ))
            .unwrap();
        let forged_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &forged_tree,
                &[local_tomb_tip.as_str(), base_tip.as_str()],
                "forged tombstone against active incoming parent",
            ))
            .unwrap();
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
                &|_| {},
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
                &|_| {},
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
        run(&code, &["config", "log.diffMerges", "combined"]);
        run(&code, &["config", "log.follow", "true"]);
        run(&code, &["config", "log.showRoot", "false"]);
        let mut right_task = read_task_doc(&code, &resolved.local_head, ids[1]);
        right_task.title = "Sibling branch edit after tombstone merge".into();
        let right_task_bytes = crate::task_sync::pretty(&right_task).unwrap();
        let mut right_paths = std::collections::BTreeMap::new();
        right_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(right_task_bytes.clone()),
        );
        let right_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &right_paths,
            ))
            .unwrap();
        let desc_right = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &right_tree,
                &[resolved.local_head.as_str()],
                "sibling task edit after tombstone merge",
            ))
            .unwrap();
        let mut merged_unrelated_paths = std::collections::BTreeMap::new();
        merged_unrelated_paths.insert(format!("tasks/{}.json", ids[1].0), Some(right_task_bytes));
        let merged_unrelated_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&descendant.local_head),
                &merged_unrelated_paths,
            ))
            .unwrap();
        let unrelated_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &merged_unrelated_tree,
                &[descendant.local_head.as_str(), desc_right.as_str()],
                "unrelated task merge after tombstone resolution",
            ))
            .unwrap();
        git_push(
            &code,
            &[
                "push",
                "origin",
                &format!("{unrelated_merge}:refs/heads/engram-data"),
            ],
        );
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
                &|_| {},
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
        let mut losing_peer_task = read_task_doc(&code, &local_tomb_tip, ids[1]);
        losing_peer_task.title = "Unpushed task edit on losing tombstone lineage".into();
        let losing_peer_bytes = crate::task_sync::pretty(&losing_peer_task).unwrap();
        let mut losing_peer_paths = std::collections::BTreeMap::new();
        losing_peer_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(losing_peer_bytes.clone()),
        );
        let losing_peer_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &losing_peer_paths,
            ))
            .unwrap();
        let losing_peer_edit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &losing_peer_tree,
                &[local_tomb_tip.as_str()],
                "unpushed edit on losing tombstone lineage",
            ))
            .unwrap();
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

        // 6e. Two successive valid competing-tombstone adoptions (`A -> B -> C`):
        // a third independent peer retires `reconcile-tomb-key` directly off
        // `base_tip` (`Active`) to `third_head_bytes`, and `resolved.local_head`
        // (`B`) adopts `third_tomb_tip` (`C`). A peer sitting at `local_tomb_tip`
        // (`A`) MUST fast-forward across BOTH valid adoptions cleanly!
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
        let mut third_tomb_paths = std::collections::BTreeMap::new();
        third_tomb_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(third_head_bytes.clone()),
        );
        third_tomb_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let third_tomb_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &third_tomb_paths,
            ))
            .unwrap();
        let third_tomb_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &third_tomb_tree,
                &[base_tip.as_str()],
                "third independent memory retirement off base",
            ))
            .unwrap();
        let second_adoption_paths = {
            let mut map = std::collections::BTreeMap::new();
            map.insert(
                "memories/reconcile-tomb-key/head.json".to_owned(),
                Some(third_head_bytes.clone()),
            );
            map
        };
        let second_adoption_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &second_adoption_paths,
            ))
            .unwrap();
        let second_adoption_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &second_adoption_tree,
                &[resolved.local_head.as_str(), third_tomb_tip.as_str()],
                "second competing tombstone adoption",
            ))
            .unwrap();
        git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            &third_tomb_tip,
            &second_adoption_merge,
        )
        .unwrap();
        git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &second_adoption_merge,
        )
        .unwrap();

        // 6f. Formatting-only single-parent `head.json` edits on EITHER the
        // older lineage (`reformatted_local`) OR the adopted side
        // (`reformatted_remote`) decode to the exact same `Head::Tombstone` and
        // MUST NOT block subsequent valid competing-tombstone merge or
        // fast-forward!
        let local_compact_bytes = serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(&local_head_bytes).unwrap(),
        )
        .unwrap();
        assert_ne!(local_compact_bytes, local_head_bytes);
        let mut reformat_local_paths = std::collections::BTreeMap::new();
        reformat_local_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_compact_bytes),
        );
        let reformat_local_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &reformat_local_paths,
            ))
            .unwrap();
        let reformatted_local = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &reformat_local_tree,
                &[local_tomb_tip.as_str()],
                "formatting-only head.json edit on local tombstone",
            ))
            .unwrap();
        let remote_compact_bytes = serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(&remote_head_bytes).unwrap(),
        )
        .unwrap();
        assert_ne!(remote_compact_bytes, remote_head_bytes);
        let mut reformat_remote_paths = std::collections::BTreeMap::new();
        reformat_remote_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_compact_bytes.clone()),
        );
        let reformat_remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&remote_tomb_tip),
                &reformat_remote_paths,
            ))
            .unwrap();
        let reformatted_remote = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &reformat_remote_tree,
                &[remote_tomb_tip.as_str()],
                "formatting-only head.json edit on remote tombstone",
            ))
            .unwrap();
        let mut reformat_merge_paths = std::collections::BTreeMap::new();
        reformat_merge_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_compact_bytes),
        );
        let reformat_merge_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&reformatted_local),
                &reformat_merge_paths,
            ))
            .unwrap();
        let reformat_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &reformat_merge_tree,
                &[reformatted_local.as_str(), reformatted_remote.as_str()],
                "competing tombstone merge after formatting-only edits",
            ))
            .unwrap();
        git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &reformatted_local,
            &reformatted_remote,
            &reformat_merge,
        )
        .unwrap();
        git::memory_fast_forward_retirements(&code, &project_id, &local_tomb_tip, &reformat_merge)
            .unwrap();

        // 7. Strict immutability checks on `memory_fast_forward_retirements`:
        // unsupported tombstone replacements MUST still fail closed!
        // 7a. Linear 1-parent rewrite of `local_tomb_tip` to `remote_head_bytes`.
        let mut linear_rewrite_paths = std::collections::BTreeMap::new();
        linear_rewrite_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_head_bytes.clone()),
        );
        let linear_rewrite_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &linear_rewrite_paths,
            ))
            .unwrap();
        let linear_rewrite_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &linear_rewrite_tree,
                &[local_tomb_tip.as_str()],
                "illegal linear tombstone rewrite",
            ))
            .unwrap();
        let linear_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &linear_rewrite_commit,
        )
        .unwrap_err();
        assert!(
            format!("{linear_err:#}").contains("changes the permanent retirement"),
            "linear 1-parent tombstone rewrite must refuse, got: {linear_err:#}"
        );

        // 7b. 2-parent merge forging a third tombstone not on either parent.
        let mut forged_merge_paths = std::collections::BTreeMap::new();
        forged_merge_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        );
        let forged_merge_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &forged_merge_paths,
            ))
            .unwrap();
        let forged_merge_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &forged_merge_tree,
                &[local_tomb_tip.as_str(), remote_tomb_tip.as_str()],
                "forged third tombstone in 2-parent merge",
            ))
            .unwrap();
        let forged_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &forged_merge_commit,
        )
        .unwrap_err();
        assert!(
            format!("{forged_ff_err:#}").contains("changes the permanent retirement"),
            "forged third tombstone in merge must refuse fast-forward, got: {forged_ff_err:#}"
        );

        // 7c. 2-parent merge resurrecting to Active followed by re-retirement.
        let mut resurrect_paths = std::collections::BTreeMap::new();
        resurrect_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(active_head_bytes.clone()),
        );
        resurrect_paths.insert(
            format!("memories/reconcile-tomb-key/{rev_id}.json"),
            Some(active_rev_bytes.clone()),
        );
        let resurrect_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &resurrect_paths,
            ))
            .unwrap();
        let resurrect_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &resurrect_tree,
                &[local_tomb_tip.as_str(), base_tip.as_str()],
                "illegal resurrection merge",
            ))
            .unwrap();
        let mut reretire_paths = std::collections::BTreeMap::new();
        reretire_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(remote_head_bytes),
        );
        reretire_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let reretire_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resurrect_merge),
                &reretire_paths,
            ))
            .unwrap();
        let reretire_commit = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &reretire_tree,
                &[resurrect_merge.as_str()],
                "re-retire after resurrection",
            ))
            .unwrap();
        let resurrect_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &reretire_commit,
        )
        .unwrap_err();
        assert!(
            format!("{resurrect_ff_err:#}").contains("changes the permanent retirement"),
            "resurrection followed by re-retirement must refuse fast-forward, got: {resurrect_ff_err:#}"
        );

        // 7d. 2-parent merge rolling `resolved.local_head` back to its strict
        // ancestor `local_tomb_tip`'s older tombstone MUST refuse!
        let mut rollback_paths = std::collections::BTreeMap::new();
        rollback_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes.clone()),
        );
        let rollback_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &rollback_paths,
            ))
            .unwrap();
        let rollback_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &rollback_tree,
                &[resolved.local_head.as_str(), local_tomb_tip.as_str()],
                "illegal rollback to strict ancestor tombstone",
            ))
            .unwrap();
        let rollback_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            &rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{rollback_ff_err:#}").contains("changes the permanent retirement"),
            "rolling tombstone back to strict ancestor must refuse fast-forward, got: {rollback_ff_err:#}"
        );

        // 7e. Copy-commit rollback bypass: a 1-parent child `copy_of_local`
        // branching off `local_tomb_tip` with an unrelated task edit still
        // carries `local_head_bytes`; merging `(resolved.local_head,
        // copy_of_local)` to roll back to `local_head_bytes` MUST refuse!
        let mut copy_task = read_task_doc(&code, &local_tomb_tip, ids[1]);
        copy_task.title = "Unrelated copy commit off losing tombstone parent".into();
        let mut copy_paths = std::collections::BTreeMap::new();
        copy_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&copy_task).unwrap()),
        );
        let copy_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &copy_paths,
            ))
            .unwrap();
        let copy_of_local = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &copy_tree,
                &[local_tomb_tip.as_str()],
                "unrelated copy commit off local_tomb_tip",
            ))
            .unwrap();
        let mut copy_rollback_paths = std::collections::BTreeMap::new();
        copy_rollback_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes.clone()),
        );
        let copy_rollback_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &copy_rollback_paths,
            ))
            .unwrap();
        let copy_rollback_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &copy_rollback_tree,
                &[resolved.local_head.as_str(), copy_of_local.as_str()],
                "illegal copy-commit rollback to earlier tombstone",
            ))
            .unwrap();
        let copy_rollback_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            &copy_rollback_merge,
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
            &copy_of_local,
            &copy_rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{copy_rollback_merge_err:#}").contains("changes the permanent retirement"),
            "copy-commit rollback must also refuse at merge publication time, got: {copy_rollback_merge_err:#}"
        );

        // 7g. Intermediate rollback between TWO `older`-lineage parents
        // (`resolved.local_head [B]` + `copy_of_local [A]` -> `copy_rollback_merge [A]`),
        // followed by adopting independent `third_tomb_tip [C]`: a peer at
        // `local_tomb_tip [A]` MUST still refuse fast-forward because the
        // intermediate merge rolled back `B -> A`!
        let mut after_rollback_paths = std::collections::BTreeMap::new();
        after_rollback_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(third_head_bytes),
        );
        let after_rollback_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&copy_rollback_merge),
                &after_rollback_paths,
            ))
            .unwrap();
        let after_rollback_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &after_rollback_tree,
                &[copy_rollback_merge.as_str(), third_tomb_tip.as_str()],
                "adopt third tombstone after intermediate rollback",
            ))
            .unwrap();
        let intermediate_rollback_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &after_rollback_merge,
        )
        .unwrap_err();
        assert!(
            format!("{intermediate_rollback_err:#}").contains("changes the permanent retirement"),
            "intermediate rollback between two older-lineage parents must refuse fast-forward, got: {intermediate_rollback_err:#}"
        );

        // 7h. Replaying byte-identical earlier tombstone `local_head_bytes` off
        // Active `base_tip` to roll `resolved.local_head [B]` back to `A` MUST
        // refuse at BOTH merge publication and fast-forward!
        let mut replay_paths = std::collections::BTreeMap::new();
        replay_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes.clone()),
        );
        replay_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let replay_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &replay_paths,
            ))
            .unwrap();
        let replay_off_base = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &replay_tree,
                &[base_tip.as_str()],
                "replay earlier local tombstone off active base",
            ))
            .unwrap();
        let mut replay_merge_paths = std::collections::BTreeMap::new();
        replay_merge_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes.clone()),
        );
        let replay_merge_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&resolved.local_head),
                &replay_merge_paths,
            ))
            .unwrap();
        let replay_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &replay_merge_tree,
                &[resolved.local_head.as_str(), replay_off_base.as_str()],
                "merge replayed earlier tombstone off active base",
            ))
            .unwrap();
        let replay_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &resolved.local_head,
            &replay_off_base,
            &replay_merge,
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
            &replay_merge,
        )
        .unwrap_err();
        assert!(
            format!("{replay_ff_err:#}").contains("changes the permanent retirement"),
            "replaying earlier tombstone off active base must refuse at fast-forward, got: {replay_ff_err:#}"
        );

        // 7i. Nested adopted-side rollback via replay off Active base:
        // `replay_merge` reverted `resolved.local_head [B] -> A` via
        // `replay_off_base [A]`. An outer merge adopting `replay_merge [A]` from
        // independent `third_tomb_tip [C]` (whose own ancestry never held `A`)
        // MUST refuse at BOTH merge publication and fast-forward!
        let mut outer_nested_paths = std::collections::BTreeMap::new();
        outer_nested_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(local_head_bytes),
        );
        let outer_nested_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&third_tomb_tip),
                &outer_nested_paths,
            ))
            .unwrap();
        let outer_nested_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &outer_nested_tree,
                &[third_tomb_tip.as_str(), replay_merge.as_str()],
                "outer merge adopting nested adopted-side replay rollback",
            ))
            .unwrap();
        let nested_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &third_tomb_tip,
            &replay_merge,
            &outer_nested_merge,
        )
        .unwrap_err();
        assert!(
            format!("{nested_merge_err:#}").contains("changes the permanent retirement"),
            "nested adopted-side replay rollback must refuse at merge time, got: {nested_merge_err:#}"
        );
        let nested_ff_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &third_tomb_tip,
            &outer_nested_merge,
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
            Some(forged_head_bytes.clone()),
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
        // parent to Active followed by re-retirement MUST refuse at BOTH merge
        // publication and fast-forward!
        let mut active_side_task = read_task_doc(&code, &base_tip, ids[1]);
        active_side_task.title = "Active sibling off base for octopus resurrection test".into();
        let mut active_side_paths = std::collections::BTreeMap::new();
        active_side_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&active_side_task).unwrap()),
        );
        let active_side_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &active_side_paths,
            ))
            .unwrap();
        let active_sibling = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &active_side_tree,
                &[base_tip.as_str()],
                "active sibling for octopus test",
            ))
            .unwrap();
        let mut octo_resurrect_paths = std::collections::BTreeMap::new();
        octo_resurrect_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(active_head_bytes),
        );
        octo_resurrect_paths.insert(
            format!("memories/reconcile-tomb-key/{rev_id}.json"),
            Some(active_rev_bytes),
        );
        let octo_resurrect_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&remote_tomb_tip),
                &octo_resurrect_paths,
            ))
            .unwrap();
        let octopus_resurrect = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &octo_resurrect_tree,
                &[
                    remote_tomb_tip.as_str(),
                    base_tip.as_str(),
                    active_sibling.as_str(),
                ],
                "3-parent octopus merge resurrecting tombstoned memory",
            ))
            .unwrap();
        let mut octo_reretire_paths = std::collections::BTreeMap::new();
        octo_reretire_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        );
        octo_reretire_paths.insert(format!("memories/reconcile-tomb-key/{rev_id}.json"), None);
        let octo_reretire_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&octopus_resurrect),
                &octo_reretire_paths,
            ))
            .unwrap();
        let after_octopus_retire = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &octo_reretire_tree,
                &[octopus_resurrect.as_str()],
                "re-retire after octopus resurrection",
            ))
            .unwrap();
        let outer_octo_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &octo_reretire_tree,
                &[local_tomb_tip.as_str(), after_octopus_retire.as_str()],
                "outer merge adopting post-octopus re-retirement",
            ))
            .unwrap();
        let octo_merge_err = git::memory_merge_local_parent_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &after_octopus_retire,
            &outer_octo_merge,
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
            &outer_octo_merge,
        )
        .unwrap_err();
        assert!(
            format!("{octo_ff_err:#}").contains("changes the permanent retirement"),
            "adopted-side octopus resurrection must refuse at fast-forward, got: {octo_ff_err:#}"
        );

        // 7f. Side-branch forged-tombstone bypass: a 1-parent child `side_forged`
        // of `remote_tomb_tip` rewrites `head.json` to a third tombstone; a
        // 2-parent merge `(local_tomb_tip, side_forged)` adopting `side_forged`'s
        // tombstone MUST refuse!
        let mut side_forged_paths = std::collections::BTreeMap::new();
        side_forged_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes.clone()),
        );
        let side_forged_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&remote_tomb_tip),
                &side_forged_paths,
            ))
            .unwrap();
        let side_forged = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &side_forged_tree,
                &[remote_tomb_tip.as_str()],
                "side-branch single-parent tombstone rewrite",
            ))
            .unwrap();
        let mut side_forged_merge_paths = std::collections::BTreeMap::new();
        side_forged_merge_paths.insert(
            "memories/reconcile-tomb-key/head.json".to_owned(),
            Some(forged_head_bytes),
        );
        let side_forged_merge_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tomb_tip),
                &side_forged_merge_paths,
            ))
            .unwrap();
        let side_forged_merge = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &side_forged_merge_tree,
                &[local_tomb_tip.as_str(), side_forged.as_str()],
                "merge adopting side-branch forged tombstone",
            ))
            .unwrap();
        let side_forged_err = git::memory_fast_forward_retirements(
            &code,
            &project_id,
            &local_tomb_tip,
            &side_forged_merge,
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
            &side_forged,
            &side_forged_merge,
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
        let code = exchange.data().code_checkout.clone();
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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let legacy_data = exchange.checkout.clone();
        let ids = exchange.ids();

        // Seed `refs/engram/data/engram-data` via initial clean sync.
        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let base_head = base.local_head;
        let legacy_head_before = git_text(&legacy_data, &["rev-parse", "HEAD"]);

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
        let (exchange, marker, _) = setup_sync_exchange();
        let code = exchange.data().code_checkout.clone();
        let legacy_data = exchange.checkout.clone();
        let common_dir = code.join(".git");
        let project_id = exchange.tree.project.project_id.clone();
        let ids = exchange.ids();

        let mut push_opts = sync_options();
        push_opts.no_push = false;
        let base = sync_runtime()
            .block_on(
                exchange
                    .a
                    .service
                    .sync_task_folder(&marker, &push_opts, |_| {}),
            )
            .unwrap();
        let base_tip = base.local_head;
        let legacy_head_before = git_text(&legacy_data, &["rev-parse", "HEAD"]);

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

        let mut remote_doc = read_task_doc(&code, &base_tip, ids[0]);
        remote_doc.title = "Remote conflicting title".into();
        let mut remote_paths = std::collections::BTreeMap::new();
        remote_paths.insert(
            format!("tasks/{}.json", ids[0].0),
            Some(crate::task_sync::pretty(&remote_doc).unwrap()),
        );
        let remote_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&base_tip),
                &remote_paths,
            ))
            .unwrap();
        let remote_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &remote_tree,
                &[base_tip.as_str()],
                "remote conflicting edit",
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

        // Prepare a competing local tip on top of `local_tip`.
        let mut competing_doc = read_task_doc(&code, &local_tip, ids[1]);
        competing_doc.title = "Competing tip before conflict checkout".into();
        let mut competing_paths = std::collections::BTreeMap::new();
        competing_paths.insert(
            format!("tasks/{}.json", ids[1].0),
            Some(crate::task_sync::pretty(&competing_doc).unwrap()),
        );
        let competing_tree = sync_runtime()
            .block_on(build_tree_from_admitted_paths(
                &code,
                &common_dir,
                Some(&local_tip),
                &competing_paths,
            ))
            .unwrap();
        let competing_tip = sync_runtime()
            .block_on(commit_tree_in(
                &code,
                &competing_tree,
                &[local_tip.as_str()],
                "competing local tip before conflict checkout",
            ))
            .unwrap();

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
                    "refs/engram/data/engram-data",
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
        fn is_git_ref_lock_contention(stderr_lower: &str) -> bool {
            // Files backend: `cannot lock ref 'refs/engram/data/engram-data'`
            // Reftable backend: `cannot lock ref 'refs/engram/data/engram-data'`
            // or repository-wide `cannot lock references` / `unable to create ...tables.list.lock`.
            (stderr_lower.contains("cannot lock ref")
                && stderr_lower.contains("refs/engram/data/engram-data"))
                || stderr_lower.contains("cannot lock references")
                || stderr_lower.contains("tables.list.lock")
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
}

//! Import changes since the last applied or confirmed own export commit.
//! Empty enrolment and explicit rebuild use the complete folder and record
//! a fresh head in the same transaction.
//!
//! An import holds the data worktree's folder lock and requires any pending
//! export to be resolved before it reads the comparison basis.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{
    LocalWorkService,
    task_sync_folder::CompleteHead,
    task_sync_folder_export::{RecoveryBasis, lock_folder, unbound_rebuild_basis_required},
};
use crate::{
    WorkId,
    storage::{
        FolderDeltaApply, FolderDeltaBasis, FolderDisk, FolderExportConfirmation, FolderHead,
        FolderSource, LegacyFolderWrites, PendingSelections, TaskSyncImportResult,
    },
    task_sync::{
        TaskDocument, TaskSyncRefusal,
        data_worktree::{AdmittedRead, DataWorktree, saved_basis_import_command},
        directory::{self, DestinationBasis},
        folder_resolution::{TaskComparisonOutput, TaskTextOverlap, TaskTextResolution},
        git,
        inventory::InventoryRoot,
        memories::{
            ImportOptions, ImportOutcome, KeyHistory, KeyImportResult, directory::PublicationLock,
        },
        progress::ExportProfile,
    },
};

#[cfg(test)]
thread_local! {
    pub(super) static DISCARDED_WRITE_HISTORICAL_PARSES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn committed_recovery_required(include_memories: bool) -> anyhow::Error {
    let recovery = saved_basis_import_command(include_memories);
    TaskSyncRefusal::CommitContextRequired
        .invalid(format!("recovery requires the clean committed task and memory folder; commit or set aside loose files, then retry `{recovery}` with your saved envelope"))
        .into()
}

fn ignored_memory_import() -> anyhow::Error {
    TaskSyncRefusal::CommitContextRequired
        .invalid("the data folder or selected memory files are ignored by Git; remove the loose files or change the ignore rules and commit the selected memories, then retry import")
        .into()
}

/// What one folder import did, and by which route.
#[derive(Debug, Serialize)]
pub struct FolderImportReceipt {
    /// `incremental`, `unchanged`, `selected`, `enrol`, `enrol-unbound` or `rebuild`.
    pub route: &'static str,
    #[serde(flatten)]
    pub result: TaskSyncImportResult,
    /// Each selected memory key's result, imported after the tasks in the
    /// same transaction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub memories: Vec<KeyImportResult>,
    /// Whether any selected memory key was not applied.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub memory_partial: bool,
    /// Immutable source of the selected memories when an import was partial.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_memory_commit: Option<String>,
    /// This host's active export profile for held-edit rebuild guidance.
    #[serde(skip)]
    pub rebuild_profile: Option<ExportProfile>,
}

/// The memory component an import includes: its selected histories, read
/// under the memory publication fence the caller holds, and per-key options.
pub struct MemoryImport<'a> {
    pub fence: &'a PublicationLock,
    pub selected: &'a BTreeMap<String, KeyHistory>,
    pub options: &'a BTreeMap<String, ImportOptions>,
    /// The encoded bytes of the selected memory files, counted against the
    /// folder's size limit.
    pub bytes: u64,
    /// Called for each new retirement after the database commits and before
    /// the recovery journal is discarded.
    pub on_retirement: Option<&'a dyn Fn(&ImportOutcome)>,
}

struct MemorySelection<'a> {
    fence: &'a PublicationLock,
    options: &'a BTreeMap<String, ImportOptions>,
    supplied: Option<(&'a BTreeMap<String, KeyHistory>, u64)>,
    on_retirement: Option<&'a dyn Fn(&ImportOutcome)>,
}

impl<'a> MemorySelection<'a> {
    fn read(&self, data: &DataWorktree) -> Result<(Cow<'a, BTreeMap<String, KeyHistory>>, u64)> {
        if let Some((histories, bytes)) = self.supplied {
            self.fence.validate(data)?;
            return Ok((Cow::Borrowed(histories), bytes));
        }
        let (histories, bytes) = crate::task_sync::memories::directory::read_locked_with_bytes(
            &AdmittedRead(data),
            self.fence,
        )?;
        Ok((Cow::Owned(histories), bytes))
    }
}

fn report_retirements(
    memories: Option<&MemorySelection<'_>>,
    results: &[KeyImportResult],
    dry_run: bool,
) {
    if !dry_run && let Some(report) = memories.and_then(|memory| memory.on_retirement) {
        for result in results {
            if let KeyImportResult::Applied { outcome, .. } = result
                && outcome.retired
            {
                report(outcome);
            }
        }
    }
}

const GIT_DEADLINE: Duration = Duration::from_secs(60);

type TaskChanges = BTreeMap<WorkId, Option<TaskDocument>>;
type BeforeLockHook<'a> = &'a mut dyn FnMut(RefImportPreCommitMeta) -> Result<()>;
type BeforeCommitHook<'a> =
    &'a mut dyn FnMut(&crate::storage::FolderDeltaOutcome, RefImportPreCommitMeta) -> Result<()>;

#[derive(Clone, Copy)]
enum ImportRoute<'a> {
    Sync(&'a str),
    Folder {
        resolved_parent: Option<&'a str>,
        resolutions: &'a BTreeMap<WorkId, &'a TaskTextOverlap>,
    },
}

struct SelectedImport {
    root: InventoryRoot,
    added: u64,
    removed: u64,
    bytes_before: u64,
    bytes_after: u64,
    prior_members: BTreeMap<WorkId, [u8; 32]>,
    changes: TaskChanges,
    completion_choices: BTreeMap<WorkId, crate::task_sync::SharedCompletion>,
    acceptance_choices: BTreeSet<WorkId>,
    selections: PendingSelections,
    legacy: Option<LegacyFolderWrites>,
    memories: BTreeMap<String, KeyHistory>,
    memory_bytes: u64,
    metadata_bytes: u64,
    structural_changes: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RefImportPreCommitMeta {
    pub(super) structural_changes: bool,
    pub(super) git_removals: bool,
    pub(super) has_task_removals: bool,
    pub(super) pre_tx_diverged: bool,
}

impl LocalWorkService {
    /// Apply explicit task IDs from the dedicated data worktree's exact commit
    /// without importing the memory component or advancing ordinary exchange.
    ///
    /// # Errors
    /// Requires an enabled writer and a confirmed, enrolled folder basis.
    /// Refuses moved or divergent input and unresolved selected planning.
    pub fn import_selected_task_sync_tasks(
        &self,
        data: &DataWorktree,
        tasks: &[WorkId],
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        anyhow::ensure!(!tasks.is_empty(), "select at least one task UUID");
        let branch = data
            .reference
            .strip_prefix("refs/heads/")
            .context("select a data branch")?;
        let _sync_lock = super::task_sync_conflict::acquire_sync_lock(
            &data.common_directory,
            &self.project_id,
            branch,
        )?;
        let _lock = lock_folder(data)?;
        Self::require_legacy_checkout_not_behind_sync_ref(data)?;
        directory::FolderWrite::require_no_unowned_journal(data)?;
        directory::require_no_capability_staging(data)?;
        let commit = data.head_commit().ok_or_else(|| {
            TaskSyncRefusal::CommitContextRequired
                .invalid("selected task import needs a committed data folder")
        })?;
        data.check_commit(commit)?;
        let envelope = directory::committed_folder_basis(data, commit)?
            .context("committed project.json is missing")?;
        if envelope.project_id != self.project_id {
            return Err(TaskSyncRefusal::OriginMismatch
                .invalid("the committed folder belongs to another project")
                .into());
        }
        let recovery = crate::task_sync::data_worktree::saved_basis_import_command_for(
            envelope.memory_capable,
            crate::task_sync::data_worktree::custom_branch_name(&data.reference),
        );
        let unavailable = || {
            TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                "selected task import needs this host's confirmed folder basis with the same notes profile; enroll or reconcile the folder first with `{recovery}`"
            ))
        };
        let lookup = ExportProfile {
            origin_machine: None,
            ..envelope.profile.clone()
        };
        let (id, head) = self
            .task_sync_folder_head(&lookup, now)?
            .ok_or_else(&unavailable)?;
        let source = head
            .import_basis()
            .filter(|_| !head.rewritten && head.exported.is_empty())
            .ok_or_else(unavailable)?;
        let profile = ExportProfile {
            origin_machine: head
                .profile
                .origin_machine
                .clone()
                .or(envelope.profile.origin_machine),
            ..head.profile.clone()
        };
        let selection = git::read_import_task_selection(
            &data.checkout,
            &self.project_id,
            &source.commit,
            commit,
            tasks,
            &recovery,
            GIT_DEADLINE,
        )?;
        let mut actor = self.actor(
            "task-sync:import",
            "import selected committed task planning",
        );
        actor.provenance_chain.push(crate::domain::ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::DerivedFrom,
            source: crate::task_sync::SELECTED_COMMIT_PROVENANCE.into(),
            reference: Some(commit.into()),
        });
        let result = self.lock_store_at(now)?.import_selected_folder_tasks(
            &id,
            &head,
            &profile,
            &actor,
            &selection,
            dry_run,
            now,
            || data.check_head(),
        )?;
        Ok(FolderImportReceipt {
            route: "selected",
            result,
            memories: Vec::new(),
            memory_partial: false,
            incoming_memory_commit: None,
            rebuild_profile: Some(head.profile),
        })
    }

    /// Import the data worktree's `.engram` folder.
    ///
    /// An ordinary import compares the clean incoming tip with the recorded
    /// last import or confirmed own export. It opens changed documents and
    /// outstanding held candidates. Only an empty bootstrap or an explicit
    /// rebuild reads the complete folder. Either route applies selected
    /// memories in the same transaction as the tasks.
    ///
    /// # Errors
    /// Refuses a read-only service, a missing opt-in, another running export
    /// or import, a pending or unconfirmed export, an uncommitted
    /// folder for an incremental import (remedy: commit it, or `--rebuild`),
    /// a complete route without a basis, a folder that carries the memory
    /// component when memories are not included, and every refusal of either
    /// route.
    pub fn import_task_sync_data_folder(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        memories: Option<&MemoryImport<'_>>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.import_task_sync_data_folder_with_resolution(
            data, basis, rebuild, dry_run, memories, None, now,
        )
    }

    /// Import an ordinary committed folder with optional compared task text.
    ///
    /// # Errors
    /// A resolution requires incremental admission of its exact commit and
    /// may resolve only the supplied, still-current task comparisons.
    #[allow(
        clippy::too_many_arguments,
        reason = "ordinary import options plus explicit task resolution"
    )]
    pub fn import_task_sync_data_folder_with_resolution(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        memories: Option<&MemoryImport<'_>>,
        resolution: Option<&TaskTextResolution>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.import_task_sync_data_folder_observed(
            data, basis, rebuild, dry_run, memories, resolution, None, now,
        )
    }

    /// Import tasks and select memories under the caller's publication fence.
    /// A complete committed import selects the histories from that commit.
    ///
    /// # Errors
    /// As for [`Self::import_task_sync_data_folder`], including memory-read refusals.
    #[allow(clippy::too_many_arguments)]
    pub fn import_task_sync_data_folder_with_memory_options(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        fence: &PublicationLock,
        options: &BTreeMap<String, ImportOptions>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.import_task_sync_data_folder_with_memory_options_and_resolution(
            data, basis, rebuild, dry_run, fence, options, None, None, now,
        )
    }

    /// Import tasks and select memories under the caller's publication fence
    /// with optional retirement notification and compared task text.
    ///
    /// # Errors
    /// As for [`Self::import_task_sync_data_folder_with_resolution`], including memory-read refusals.
    #[allow(
        clippy::too_many_arguments,
        reason = "shared-stream memory import options plus retirement callback and task resolution"
    )]
    pub fn import_task_sync_data_folder_with_memory_options_and_resolution(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        fence: &PublicationLock,
        options: &BTreeMap<String, ImportOptions>,
        on_retirement: Option<&dyn Fn(&ImportOutcome)>,
        resolution: Option<&TaskTextResolution>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.import_task_sync_data_folder_with_shared_memories_observed(
            data,
            basis,
            rebuild,
            dry_run,
            fence,
            options,
            on_retirement,
            resolution,
            None,
            now,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "an incremental import can return comparisons beside its mutation result"
    )]
    pub(super) fn import_task_sync_data_folder_observed(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        memories: Option<&MemoryImport<'_>>,
        resolution: Option<&TaskTextResolution>,
        comparisons: Option<&mut TaskComparisonOutput>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        let selection = memories.map(|memory| MemorySelection {
            fence: memory.fence,
            options: memory.options,
            supplied: Some((memory.selected, memory.bytes)),
            on_retirement: memory.on_retirement,
        });
        self.import_folder(
            data,
            basis,
            rebuild,
            dry_run,
            selection.as_ref(),
            resolution,
            comparisons,
            now,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "shared-stream memory selection plus comparison output and retirement callback"
    )]
    pub(super) fn import_task_sync_data_folder_with_shared_memories_observed(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        fence: &PublicationLock,
        options: &BTreeMap<String, ImportOptions>,
        on_retirement: Option<&dyn Fn(&ImportOutcome)>,
        resolution: Option<&TaskTextResolution>,
        comparisons: Option<&mut TaskComparisonOutput>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        let selection = MemorySelection {
            fence,
            options,
            supplied: None,
            on_retirement,
        };
        self.import_folder(
            data,
            basis,
            rebuild,
            dry_run,
            Some(&selection),
            resolution,
            comparisons,
            now,
        )
    }

    /// A pending incremental write still has a verified predecessor.
    /// Replay and import must compare against exactly the same source.
    pub(super) fn folder_import_source(
        &self,
        head: &FolderHead,
        now: DateTime<Utc>,
    ) -> Result<Option<FolderSource>> {
        if matches!(head.disk, FolderDisk::Written { .. }) && !head.rewritten {
            Ok(self
                .read_store_at(now)?
                .task_sync_folder_import_basis(head)?)
        } else {
            Ok(head.import_basis())
        }
    }

    /// Incrementally import an exact commit from a detached sync reference
    /// (`refs/engram/data/<branch>`) directly from Git objects without reading
    /// or mutating any shared data worktree on disk.
    #[allow(
        clippy::too_many_arguments,
        reason = "shared ref-only import entry point for sync"
    )]
    pub(super) fn import_task_sync_commit_from_ref(
        &self,
        repo: &Path,
        sync_ref: &str,
        incoming: &str,
        include_memories: bool,
        read_memories: bool,
        verified_memory_bytes: Option<u64>,
        known_basis: Option<(&directory::FolderBasis, &crate::ObjectId)>,
        captured_memories: Option<&mut Option<(String, BTreeMap<String, KeyHistory>)>>,
        progress: &mut super::task_sync_sync::SyncProgress<impl Fn(&ImportOutcome)>,
        confirmation: Option<&FolderExportConfirmation>,
        comparisons: Option<&mut TaskComparisonOutput>,
        now: DateTime<Utc>,
    ) -> Result<(FolderImportReceipt, u64)> {
        self.run_task_sync_commit_from_ref(
            repo,
            sync_ref,
            incoming,
            include_memories,
            read_memories,
            verified_memory_bytes,
            known_basis.map(|(basis, _)| basis),
            captured_memories,
            progress,
            confirmation,
            comparisons,
            None,
            None,
            &BTreeSet::new(),
            known_basis.map(|(_, head)| head),
            None,
            None,
            now,
        )
    }

    /// Admit and commit a conflict-resolution merge commit inside one SQLite
    /// `BEGIN IMMEDIATE` write transaction, invoking `before_commit` after full
    /// task+memory admission and before committing SQLite so pinning,
    /// `Publishing`, and CAS `update-ref` are fenced against concurrent local
    /// claims or memory edits.
    #[allow(
        clippy::too_many_arguments,
        reason = "fenced conflict-resolution admission, publication, and import"
    )]
    pub(super) fn import_and_publish_conflict_resolution_from_ref(
        &self,
        repo: &Path,
        sync_ref: &str,
        expected_ref_tip: &str,
        incoming: &str,
        include_memories: bool,
        captured_memories: Option<&mut Option<(String, BTreeMap<String, KeyHistory>)>>,
        progress: &mut super::task_sync_sync::SyncProgress<impl Fn(&ImportOutcome)>,
        comparisons: Option<&mut TaskComparisonOutput>,
        decisions: Option<&BTreeSet<WorkId>>,
        title_exclusions: &BTreeSet<WorkId>,
        expected_head_id: &crate::ObjectId,
        mut before_commit: impl FnMut(&crate::storage::FolderDeltaOutcome) -> Result<()>,
        now: DateTime<Utc>,
    ) -> Result<(FolderImportReceipt, u64)> {
        let mut adapted = |outcome: &crate::storage::FolderDeltaOutcome,
                           _meta: RefImportPreCommitMeta| {
            before_commit(outcome)
        };
        self.run_task_sync_commit_from_ref(
            repo,
            sync_ref,
            incoming,
            include_memories,
            include_memories,
            None,
            None,
            captured_memories,
            progress,
            None,
            comparisons,
            Some(expected_ref_tip),
            decisions,
            title_exclusions,
            Some(expected_head_id),
            None,
            Some(&mut adapted),
            now,
        )
    }

    /// Admit and commit a fast-forward, legacy-descendant adoption, or
    /// ordinary/envelope-only divergent merge commit inside one SQLite
    /// `BEGIN IMMEDIATE` write transaction. `before_lock` runs before acquiring
    /// the SQLite write lock so known snapshot-level Git checks avoid holding
    /// the write lock; `before_commit` runs inside `BEGIN IMMEDIATE` after full
    /// task+memory admission and before committing SQLite so CAS `update-ref`
    /// is fenced against concurrent local claims, memory revisions, or exports.
    #[allow(
        clippy::too_many_arguments,
        reason = "fenced sync-ref admission, publication, and import"
    )]
    pub(super) fn import_and_publish_merge_from_ref(
        &self,
        repo: &Path,
        sync_ref: &str,
        expected_ref_tip: &str,
        incoming: &str,
        include_memories: bool,
        read_memories: bool,
        verified_memory_bytes: Option<u64>,
        progress: &mut super::task_sync_sync::SyncProgress<impl Fn(&ImportOutcome)>,
        confirmation: Option<&FolderExportConfirmation>,
        expected_head_id: Option<&crate::ObjectId>,
        comparisons: Option<&mut TaskComparisonOutput>,
        mut before_lock: impl FnMut(RefImportPreCommitMeta) -> Result<()>,
        mut before_commit: impl FnMut(
            &crate::storage::FolderDeltaOutcome,
            RefImportPreCommitMeta,
        ) -> Result<()>,
        now: DateTime<Utc>,
    ) -> Result<(FolderImportReceipt, u64)> {
        self.run_task_sync_commit_from_ref(
            repo,
            sync_ref,
            incoming,
            include_memories,
            read_memories,
            verified_memory_bytes,
            None,
            None,
            progress,
            confirmation,
            comparisons,
            Some(expected_ref_tip),
            None,
            &BTreeSet::new(),
            expected_head_id,
            Some(&mut before_lock),
            Some(&mut before_commit),
            now,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "shared ref-only sync import and fenced pre-CAS admission implementation"
    )]
    fn run_task_sync_commit_from_ref(
        &self,
        repo: &Path,
        sync_ref: &str,
        incoming: &str,
        include_memories: bool,
        read_memories: bool,
        verified_memory_bytes: Option<u64>,
        known_basis: Option<&directory::FolderBasis>,
        captured_memories: Option<&mut Option<(String, BTreeMap<String, KeyHistory>)>>,
        progress: &mut super::task_sync_sync::SyncProgress<impl Fn(&ImportOutcome)>,
        confirmation: Option<&FolderExportConfirmation>,
        comparisons: Option<&mut TaskComparisonOutput>,
        expected_ref_tip: Option<&str>,
        decisions: Option<&BTreeSet<WorkId>>,
        title_exclusions: &BTreeSet<WorkId>,
        expected_head_id: Option<&crate::ObjectId>,
        before_lock: Option<BeforeLockHook<'_>>,
        before_commit: Option<BeforeCommitHook<'_>>,
        now: DateTime<Utc>,
    ) -> Result<(FolderImportReceipt, u64)> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        let verify_sync_ref = || -> Result<()> {
            if let Some(tip) = expected_ref_tip {
                crate::task_sync::data_worktree::check_ref_at(repo, sync_ref, tip)
            } else if confirmation.is_some() {
                crate::task_sync::data_worktree::check_ref_contains_commit(repo, sync_ref, incoming)
            } else {
                crate::task_sync::data_worktree::check_ref_at(repo, sync_ref, incoming)
            }
        };
        verify_sync_ref()?;
        let incoming_basis = match known_basis {
            Some(basis) => Cow::Borrowed(basis),
            None => Cow::Owned(
                directory::committed_folder_basis_in(repo, incoming)?
                    .context("the sync branch commit is missing .engram/project.json")?,
            ),
        };
        if incoming_basis.project_id != self.project_id {
            return Err(TaskSyncRefusal::OriginMismatch
                .invalid("the folder belongs to a different project")
                .into());
        }
        if incoming_basis.memory_capable && !include_memories {
            return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
                .invalid("memory-capable profile requires explicit --include-memories")
                .into());
        }
        let confirmation = confirmation.filter(|proof| {
            proof.head.profile.include_notes == incoming_basis.profile.include_notes
        });
        let lookup = ExportProfile {
            include_notes: incoming_basis.profile.include_notes,
            origin_machine: None,
        };
        let recorded = match confirmation {
            Some(proof) => Some((proof.expected.clone(), proof.comparison_head())),
            None => self.task_sync_folder_head(&lookup, now)?,
        };
        let (id, head) = recorded.ok_or_else(|| {
            TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid("import the committed data folder to enroll this host before syncing")
        })?;
        if let Some(expected_id) = expected_head_id
            && &id != expected_id
        {
            return Err(TaskSyncRefusal::BaselineHeadMoved
                .invalid("SQLite folder head moved after sync candidate validation; retry sync")
                .into());
        }
        // A provisional export can account for a task as shared even
        // though the agent chose its old committed bytes. Never publish
        // a decision through that recovery path.
        if decisions.is_some() && matches!(head.disk, FolderDisk::Written { .. }) {
            return Err(TaskSyncRefusal::DivergentPlanning.invalid(
                "a manual export is still pending. Preserve and confirm that export before resolving against fresh inputs",
            ).into());
        }
        if head.rebuild_needs_complete_import() {
            return Err(unbound_rebuild_basis_required(include_memories, None));
        }
        let recovery = saved_basis_import_command(include_memories);
        let source = self.folder_import_source(&head, now)?
        .ok_or_else(|| {
            TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                "the export has no confirmed commit, or the folder has no committed comparison basis. Preserve the data, confirm the exact export before merging, or run `{recovery}` with your saved envelope",
            ))
        })?;
        let rendering = ExportProfile {
            origin_machine: head
                .profile
                .origin_machine
                .clone()
                .or_else(|| incoming_basis.profile.origin_machine.clone()),
            ..head.profile.clone()
        };
        let same_tip = incoming == source.commit
            && head.pending.is_empty()
            && !matches!(head.disk, FolderDisk::Written { .. });
        let mut memories: Cow<'_, BTreeMap<String, KeyHistory>> = Cow::Owned(BTreeMap::new());
        let mut memory_bytes = 0_u64;
        let selection = if !same_tip || read_memories || before_commit.is_some() {
            if known_basis.is_none() {
                verify_sync_ref()?;
            }
            let mut selection = self.select_import(
                repo,
                &head,
                &source,
                incoming,
                include_memories,
                read_memories,
                ImportRoute::Sync(sync_ref),
                now,
            )?;
            if read_memories {
                memories = Cow::Owned(std::mem::take(&mut selection.memories));
                memory_bytes = selection.memory_bytes;
            } else if include_memories {
                memory_bytes = if let Some(cached) = verified_memory_bytes {
                    cached
                } else {
                    let (_, mem_sizes) =
                        crate::task_sync::data_worktree::committed_envelope_and_memory_sizes_in(
                            repo, incoming,
                        )?;
                    mem_sizes
                        .values()
                        .try_fold(0_u64, |acc, &size| acc.checked_add(size))
                        .context("committed memory size overflow")?
                };
            }
            Some(selection)
        } else {
            if include_memories && let Some(cached) = verified_memory_bytes {
                memory_bytes = cached;
            }
            None
        };
        if same_tip && memories.is_empty() && before_commit.is_none() {
            let confirmed_id = if let Some(proof) = confirmation {
                self.lock_store_at(now)?.confirm_task_sync_folder_export(
                    proof,
                    false,
                    include_memories,
                    now,
                    verify_sync_ref,
                )?
            } else {
                self.read_store_at(now)?.check_task_sync_folder_unchanged(
                    &self.project_id,
                    &rendering,
                    &id,
                    include_memories,
                )?;
                verify_sync_ref()?;
                id
            };
            progress.confirmed(incoming, confirmed_id, true);
            if read_memories && let Some(slot) = captured_memories {
                *slot = Some((incoming.to_owned(), memories.into_owned()));
            }
            return Ok((
                FolderImportReceipt {
                    route: "unchanged",
                    result: TaskSyncImportResult {
                        task_count: usize::try_from(source.task_count).unwrap_or(usize::MAX),
                        changed: false,
                        dry_run: false,
                        tasks: Vec::new(),
                    },
                    memories: Vec::new(),
                    memory_partial: false,
                    incoming_memory_commit: None,
                    rebuild_profile: Some(head.profile),
                },
                memory_bytes,
            ));
        }
        let selection = selection.context("incremental import selection is missing")?;
        let count = source
            .task_count
            .checked_sub(selection.removed)
            .and_then(|count| count.checked_add(selection.added))
            .ok_or_else(|| {
                TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                    "the changed paths do not fit the recorded task count; run `{recovery}` with your saved envelope",
                ))
            })?;
        let normalize_task_bytes = || -> Result<u64> {
            let (paths, git_task_bytes, _) =
                crate::task_sync::data_worktree::committed_task_files_in(repo, incoming)?;
            let actual_tasks = paths
                .iter()
                .filter(|path| path.starts_with(".engram/tasks/"))
                .count();
            if u64::try_from(actual_tasks)? != count {
                return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                    .invalid(format!(
                        "the changed paths do not fit the recorded task count; run `{recovery}` with your saved envelope",
                    ))
                    .into());
            }
            Ok(git_task_bytes)
        };
        let mut normalized = false;
        let mut task_bytes = if let Some(bytes) = source
            .task_bytes
            .checked_sub(selection.bytes_before)
            .and_then(|bytes| bytes.checked_add(selection.bytes_after))
            .filter(|&bytes| count > 0 || bytes == 0)
        {
            bytes
        } else {
            normalized = true;
            normalize_task_bytes()?
        };
        if let Err(error) = directory::admit_folder_size(
            count,
            task_bytes
                .saturating_add(selection.metadata_bytes)
                .saturating_add(memory_bytes),
        ) {
            if !normalized
                && matches!(
                    error.downcast_ref::<crate::storage::StoreError>(),
                    Some(crate::storage::StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::DestinationTreeLimit,
                        ..
                    })
                )
            {
                task_bytes = normalize_task_bytes()?;
                directory::admit_folder_size(
                    count,
                    task_bytes
                        .saturating_add(selection.metadata_bytes)
                        .saturating_add(memory_bytes),
                )?;
            } else {
                return Err(error);
            }
        }
        // The Git count is inventory arithmetic only. An absent pending
        // task can retire on this retry without a new deletion in Git.
        let has_task_removals =
            selection.removed > 0 || selection.changes.values().any(Option::is_none);
        // The committed graph and its memory targets were already checked
        // for an unchanged absence. Only the Git delta can change them.
        // The native import and ref fence still cover every pending removal.
        let structural_changes = selection.structural_changes;
        let actor = self.actor("task-sync:import", "import reported task planning state");
        let resolution_peer = std::mem::take(&mut progress.resolution_peer);
        let basis = if selection.legacy.is_some() {
            FolderDeltaBasis::Recovered
        } else {
            FolderDeltaBasis::Sync {
                prior_members: &selection.prior_members,
                completion_choices: &selection.completion_choices,
                acceptance_choices: &selection.acceptance_choices,
                decisions,
                resolution_peer: &resolution_peer,
                title_exclusions,
                deferred: progress
                    .opening
                    .deferred
                    .as_ref()
                    .map(|edits| (&edits.cut, &edits.tasks)),
            }
        };
        let writes = selection.legacy.unwrap_or_default();
        let empty_options = BTreeMap::new();
        let pre_tx_diverged = if before_commit.is_some() && structural_changes {
            let current_cut = self
                .read_store_at(now)?
                .task_sync_project_cut(&self.project_id)?;
            expected_ref_tip.is_some_and(|tip| tip != source.commit)
                || current_cut != head.cut
                || !head.pending.is_empty()
                || !head.unexported.is_empty()
                || matches!(head.disk, FolderDisk::Written { .. })
        } else {
            false
        };
        let meta = RefImportPreCommitMeta {
            structural_changes,
            git_removals: selection.removed > 0,
            has_task_removals,
            pre_tx_diverged,
        };
        if let Some(hook) = before_lock {
            hook(meta)?;
        }
        #[cfg(test)]
        if let Some(hook) =
            super::task_sync_conflict::BEFORE_REF_IMPORT_SQLITE_LOCK.with(std::cell::Cell::take)
        {
            hook()?;
        }
        let resolving = std::mem::take(&mut progress.resolving);
        let resolutions = resolving.iter().map(|entry| (entry.task, entry)).collect();
        let outcome = self
            .lock_store_at(now)?
            .apply_task_sync_folder_delta_with_confirmation(
                &FolderDeltaApply {
                    project: &self.project_id,
                    actor: &actor,
                    profile: &rendering,
                    head: &id,
                    incoming: FolderSource {
                        commit: incoming.to_owned(),
                        inventory_root: selection.root,
                        task_count: count,
                        task_bytes,
                    },
                    changes: &selection.changes,
                    shared: &writes.shared,
                    discarded: &writes.discarded,
                    written: &writes.written,
                    memories: &memories,
                    memory_options: &empty_options,
                    dry_run: false,
                    now,
                },
                confirmation,
                basis,
                include_memories,
                None,
                &resolutions,
                comparisons,
                &writes.uncertain_notes,
                &selection.selections,
                |outcome| {
                    progress.prepare_import(incoming, outcome)?;
                    if known_basis.is_some() && has_task_removals {
                        // Direct replay has no publication hook. Its private
                        // tip still needs the same fence as a new merge.
                        super::task_sync_sync::commit_sync_tip(
                            repo, sync_ref, incoming, incoming, true,
                        )?;
                    } else {
                        verify_sync_ref()?;
                    }
                    if let Some(hook) = before_commit {
                        hook(outcome, meta)?;
                    }
                    Ok::<(), anyhow::Error>(())
                },
            )?;
        progress.committed(incoming, &outcome);
        // Independent unpublished planning can be exported before
        // opening the comparison. Live claims and refused memories
        // still have to be reported first.
        let retry_unpublished = |row: &crate::storage::TaskSyncTaskResult| {
            super::task_sync_sync::task_hold_admitted(row, None)
        };
        if !outcome.released.is_empty()
            && outcome
                .head
                .import_basis()
                .is_some_and(|source| source.commit == incoming)
            && !super::task_sync_sync::memory_refused(&outcome.memories)
            && outcome.released.len()
                == outcome
                    .result
                    .tasks
                    .iter()
                    .filter(|row| {
                        row.status != crate::storage::TaskSyncTaskStatus::Applied
                            && !retry_unpublished(row)
                    })
                    .count()
        {
            progress.released = Some(super::task_sync_sync::ReleasedPlanning {
                head: outcome.head_id,
                overlaps: outcome.released,
                retry_unpublished: outcome.result.tasks.iter().any(retry_unpublished),
                unexported: outcome
                    .head
                    .unexported
                    .iter()
                    .filter(|id| !outcome.head.pending.contains_key(*id))
                    .copied()
                    .collect(),
            });
        }
        for result in &outcome.memories {
            if let KeyImportResult::Applied { outcome, .. } = result
                && outcome.retired
            {
                (progress.on_retirement)(outcome);
            }
        }
        if read_memories && let Some(slot) = captured_memories {
            *slot = Some((incoming.to_owned(), memories.into_owned()));
        }
        Ok((
            FolderImportReceipt {
                route: if outcome.head == head {
                    "unchanged"
                } else {
                    "incremental"
                },
                result: outcome.result,
                memories: outcome.memories,
                memory_partial: outcome.memory_partial,
                incoming_memory_commit: outcome.memory_partial.then(|| incoming.to_owned()),
                rebuild_profile: Some(outcome.head.profile),
            },
            memory_bytes,
        ))
    }

    fn require_legacy_checkout_not_behind_sync_ref(data: &DataWorktree) -> Result<()> {
        if let Some(branch) = data.reference.strip_prefix("refs/heads/")
            && let Some(legacy_tip) = data.head_commit()
        {
            let sync_ref = super::task_sync_sync::sync_ref_name(branch);
            let raw = crate::task_sync::git::query(
                &data.code_checkout,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{sync_ref}^{{commit}}"),
                ],
                true,
                None,
                GIT_DEADLINE,
            )?;
            let sync_tip = std::str::from_utf8(&raw)?.trim();
            if !sync_tip.is_empty() && sync_tip != legacy_tip {
                if crate::task_sync::data_worktree::is_ancestor_sync(
                    &data.code_checkout,
                    legacy_tip,
                    sync_tip,
                )? {
                    return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                        .invalid(format!(
                            "the attached data worktree ({legacy_tip}) is behind the active sync reference {sync_ref} ({sync_tip}); run `engram task-sync sync` instead of manual import from the stale checkout"
                        ))
                        .into());
                }
                if !crate::task_sync::data_worktree::is_ancestor_sync(
                    &data.code_checkout,
                    sync_tip,
                    legacy_tip,
                )? {
                    return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                        .invalid(format!(
                            "the attached data worktree ({legacy_tip}) has diverged from the active sync reference {sync_ref} ({sync_tip}); reconcile the legacy branch before importing"
                        ))
                        .into());
                }
            }
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "shared folder import entry point for both supplied and streaming memory selections"
    )]
    fn import_folder(
        &self,
        data: &DataWorktree,
        basis: Option<&DestinationBasis>,
        rebuild: bool,
        dry_run: bool,
        memories: Option<&MemorySelection<'_>>,
        resolution: Option<&TaskTextResolution>,
        comparisons: Option<&mut TaskComparisonOutput>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        let _sync_lock = data
            .reference
            .strip_prefix("refs/heads/")
            .map(|branch| {
                super::task_sync_conflict::acquire_sync_lock(
                    &data.common_directory,
                    &self.project_id,
                    branch,
                )
            })
            .transpose()?;
        let _lock = lock_folder(data)?;
        Self::require_legacy_checkout_not_behind_sync_ref(data)?;
        directory::FolderWrite::require_no_unowned_journal(data)?;
        if memories.is_none() {
            let saved_basis = matches!(basis, Some(DestinationBasis::Recorded(_)));
            self.require_task_only_folder(data, "import", saved_basis, now)?;
        } else {
            crate::task_sync::memories::directory::require_no_pending_publication(data)?;
        }
        let recovery_command = crate::task_sync::data_worktree::saved_basis_import_command_for(
            memories.is_some(),
            crate::task_sync::data_worktree::custom_branch_name(&data.reference),
        );
        directory::require_no_capability_staging(data)?;
        let envelope = data.checkout.join(".engram").join("project.json");
        let incoming_basis = directory::read_folder_basis(&envelope)
            .with_context(|| format!("reading {}", envelope.display()))?;
        if incoming_basis.project_id != self.project_id {
            return Err(TaskSyncRefusal::OriginMismatch
                .invalid("the folder belongs to a different project")
                .into());
        }
        if incoming_basis.memory_capable && memories.is_none() {
            return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
                .invalid("memory-capable profile requires explicit --include-memories")
                .into());
        }
        let import_scope = if memories.is_some() {
            super::task_sync_folder_export::FolderImportScope::TasksAndMemories
        } else {
            super::task_sync_folder_export::FolderImportScope::TasksOnly
        };
        let recovery = self.prepare_folder_import(
            data,
            basis,
            incoming_basis.profile.include_notes,
            import_scope,
            rebuild,
            dry_run,
            now,
        )?;
        let confirmation = recovery.confirmation.as_ref().filter(|proof| {
            proof.head.profile.include_notes == incoming_basis.profile.include_notes
        });
        let lookup = ExportProfile {
            include_notes: incoming_basis.profile.include_notes,
            origin_machine: None,
        };
        let recorded = match confirmation {
            Some(proof) => Some((proof.expected.clone(), proof.comparison_head())),
            None => self.task_sync_folder_head(&lookup, now)?,
        };
        // The alias local planning is rendered under for admission: this
        // host's own, or the folder's while this host has exported none.
        let rendering = |head: &FolderHead| ExportProfile {
            origin_machine: head
                .profile
                .origin_machine
                .clone()
                .or_else(|| incoming_basis.profile.origin_machine.clone()),
            ..head.profile.clone()
        };
        if basis.is_none()
            && recorded
                .as_ref()
                .is_some_and(|(_, head)| head.rebuild_needs_complete_import())
        {
            return Err(unbound_rebuild_basis_required(
                memories.is_some(),
                crate::task_sync::data_worktree::custom_branch_name(&data.reference),
            ));
        }
        let basis = match (rebuild, basis, recorded.as_ref()) {
            (false, None, Some((id, head))) => {
                let source = self.folder_import_source(head, now)?
                .ok_or_else(|| {
                    TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                        "the export has no confirmed commit, or the folder has no committed comparison basis. Preserve the data, confirm the exact export before merging, or run `{recovery_command}` with your saved envelope",
                    ))
                })?;
                let receipt = self.import_incremental(
                    data,
                    id,
                    head,
                    &source,
                    &rendering(head),
                    dry_run,
                    memories,
                    confirmation,
                    resolution,
                    comparisons,
                    now,
                )?;
                report_retirements(memories, &receipt.memories, dry_run);
                recovery.finish(data)?;
                return Ok(receipt);
            }
            (false, Some(DestinationBasis::Empty), _) => {
                anyhow::ensure!(
                    resolution.is_none(),
                    "compared task text can only be applied by the incremental import of a committed folder"
                );
                if recorded.is_some() {
                    return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                        .invalid(format!("an empty-basis bootstrap requires an empty project with no recorded folder head; use ordinary import for this enrolled folder, or run `{recovery_command}` with your saved envelope"))
                        .into());
                }
                self.read_store_at(now)?
                    .require_task_sync_folder_bootstrap(&self.project_id, &recovery_command)?;
                &DestinationBasis::Empty
            }
            (true, Some(basis @ DestinationBasis::Recorded(_)), _) => {
                anyhow::ensure!(
                    resolution.is_none(),
                    "compared task text can only be applied by the incremental import of a committed folder"
                );
                basis
            }
            _ => {
                anyhow::ensure!(
                    resolution.is_none(),
                    "compared task text can only be applied by the incremental import of a committed folder"
                );
                return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                    .invalid(format!(
                        "import from a confirmed committed basis, bootstrap an empty project with `--empty-basis`, or run `{recovery_command}` with your saved envelope",
                    ))
                    .into());
            }
        };
        if recovery
            .replacement_profile
            .is_some_and(|notes| notes != incoming_basis.profile.include_notes)
        {
            return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid("the retained export belongs to a different note profile; use the saved basis for that profile to recover it")
                .into());
        }
        let recovery_required = || committed_recovery_required(memories.is_some());
        let (committed, ignored_memories) = data.folder_import_tip(memories.is_some())?;
        if recovery.committed_basis.is_some() && committed.is_none() {
            return Err(recovery_required());
        }
        if ignored_memories {
            return Err(ignored_memory_import());
        }
        let require_matching_checkout =
            recovery.committed_basis == Some(RecoveryBasis::MatchingCheckout);
        let checkout_folder = if committed.is_none() || require_matching_checkout {
            if let Some(memories) = memories {
                memories.fence.validate(data)?;
            }
            Some(directory::read_resolved_data_folder_profile(
                &AdmittedRead(data),
                memories.is_some(),
            )?)
        } else {
            if let Some(memories) = memories {
                memories.fence.validate(data)?;
            }
            None
        };
        let mut selected = match memories
            .filter(|memory| checkout_folder.is_some() || memory.supplied.is_some())
        {
            Some(memory) => memory.read(data)?.0,
            None => Cow::Owned(BTreeMap::new()),
        };
        let (tree, folder_profile, task_bytes) = if let Some(commit) = committed.as_deref() {
            data.check_commit(commit)?;
            // Catch loose task files hidden by an ignore rule while taking
            // the task documents themselves from the admitted commit.
            let (paths, task_bytes, metadata_bytes) = data.committed_task_files(commit)?;
            if paths != directory::committed_task_paths(&AdmittedRead(data))? {
                return Err(TaskSyncRefusal::CommitContextRequired
                    .invalid(format!(
                        "the data folder's task files differ from its commit {commit}, for example a task file an ignore rule hides from Git: commit or remove it, then import again"
                    ))
                    .into());
            }
            // Git can transform a file on checkout without making it dirty.
            // Apply the committed documents so the next diff compares the
            // same prior leaves. This also validates committed memory modes.
            let snapshot = git::read_folder_snapshot_bounded(
                &data.checkout,
                &self.project_id,
                commit,
                GIT_DEADLINE,
            )?;
            if let Some(folder) = checkout_folder {
                if snapshot.tasks.tree != folder.tree
                    || snapshot.tasks.envelope != incoming_basis
                    || (memories.is_some() && snapshot.memories != *selected)
                {
                    return Err(recovery_required());
                }
            } else if snapshot.tasks.envelope != incoming_basis {
                return Err(TaskSyncRefusal::CommitContextRequired
                    .invalid("project.json differs from its committed envelope; check out the committed folder and retry import")
                    .into());
            }
            directory::admit_folder_size(
                u64::try_from(snapshot.tasks.tree.tasks.len())?,
                task_bytes
                    .saturating_add(metadata_bytes)
                    .saturating_add(u64::try_from(snapshot.memory_bytes)?),
            )?;
            if !require_matching_checkout
                && memories.is_some_and(|memory| memory.supplied.is_none())
            {
                selected = Cow::Owned(snapshot.memories);
            }
            (
                snapshot.tasks.tree,
                snapshot.tasks.envelope.profile,
                task_bytes,
            )
        } else {
            let folder = checkout_folder.context("loose folder selection is missing")?;
            let task_bytes =
                super::task_sync_folder_export::stored_task_bytes(&data.checkout.join(".engram"))?;
            (folder.tree, folder.profile, task_bytes)
        };
        let root = tree
            .tasks
            .iter()
            .try_fold(InventoryRoot::ZERO, InventoryRoot::including)?;
        let task_count = u64::try_from(tree.tasks.len())?;
        let confirmed_comparison = if let (Some(proof), DestinationBasis::Recorded(recorded)) =
            (confirmation, basis)
            && let Some(incremental) = &recorded.incremental
            && proof.head.profile == recorded.profile
            && proof.head.inventory_root == incremental.inventory_root
            && proof.head.task_count == incremental.task_count
            && proof.head.cut == incremental.cut
        {
            if committed.as_deref() == Some(proof.commit.as_str()) {
                Some(tree.clone())
            } else {
                super::task_sync_folder_export::optional_git_witness(
                    git::read_task_snapshot_bounded(
                        &data.checkout,
                        &self.project_id,
                        &proof.commit,
                        GIT_DEADLINE,
                    )
                    .map(|snapshot| Some(snapshot.tree)),
                )?
            }
        } else {
            None
        };
        let held_rebuild_comparison = if let (
            Some((_, expected_head, rebuild_commit)),
            DestinationBasis::Recorded(recorded),
        ) = (recovery.retained_rebuild_head.as_ref(), basis)
            && rebuild
            && committed.is_some()
            && expected_head.reason == crate::storage::FolderHeadReason::Rebuild
            && let Some(incremental) = &recorded.incremental
            && expected_head.profile == recorded.profile
            && expected_head.inventory_root == incremental.inventory_root
            && expected_head.task_count == incremental.task_count
            && expected_head.cut == incremental.cut
        {
            let snapshot_tree = if committed.as_deref() == Some(rebuild_commit.as_str()) {
                Some(tree.clone())
            } else {
                super::task_sync_folder_export::optional_git_witness(
                    git::read_task_snapshot_bounded(
                        &data.checkout,
                        &self.project_id,
                        rebuild_commit,
                        GIT_DEADLINE,
                    )
                    .map(|snapshot| Some(snapshot.tree)),
                )?
            };
            snapshot_tree
                .map(|candidate| -> Result<Option<crate::task_sync::TaskTree>> {
                    let candidate_root = candidate
                        .tasks
                        .iter()
                        .try_fold(InventoryRoot::ZERO, InventoryRoot::including)?;
                    let count_matches = u64::try_from(candidate.tasks.len())?
                        == incremental.task_count
                        && candidate_root == incremental.inventory_root;
                    Ok(count_matches.then_some(candidate))
                })
                .transpose()?
                .flatten()
        } else {
            None
        };
        let owned_rebuild_basis =
            if rebuild && committed.is_some() && matches!(basis, DestinationBasis::Recorded(_)) {
                if let Some(tree) = confirmed_comparison.as_ref()
                    && confirmation.is_some_and(|proof| proof.explicit_rebuild)
                {
                    Some(crate::storage::OwnedRebuildSource::Confirmed(tree))
                } else if let (
                    Some((expected_head_id, expected_head, _)),
                    Some(committed_rebuild_tree),
                ) = (
                    recovery.retained_rebuild_head.as_ref(),
                    held_rebuild_comparison.as_ref(),
                ) {
                    Some(crate::storage::OwnedRebuildSource::RecordedHead {
                        expected_head_id,
                        expected_head,
                        tree: committed_rebuild_tree,
                    })
                } else {
                    None
                }
            } else {
                None
            };
        let empty_options = BTreeMap::new();
        let options = memories.map_or(&empty_options, |memory| memory.options);
        let (outcome, head) = self.import_task_sync_folder_with_head(
            (&tree, &folder_profile),
            basis,
            &selected,
            options,
            dry_run,
            now,
            Some(CompleteHead {
                include_memories: memories.is_some(),
                previous: recorded.as_ref().map(|(id, _)| id),
                confirmation,
                owned_rebuild_basis,
                uncertain_notes: &recovery.uncertain_notes,
                comparison: confirmed_comparison
                    .as_ref()
                    .or(recovery.retained_comparison.as_ref()),
                commit: committed.clone(),
                inventory_root: root,
                task_count,
                task_bytes,
                rebuild,
            }),
            // One session syncs a data folder at a time: the folder admitted
            // above is not listed again, and both HEAD and sync_ref freshness
            // are checked before applying.
            || {
                data.check_head()?;
                Self::require_legacy_checkout_not_behind_sync_ref(data)
            },
        )?;
        report_retirements(memories, &outcome.memories, dry_run);
        let needs_imported_head = recovery.committed_basis.is_some() || confirmation.is_some();
        if !needs_imported_head
            || head
                .as_ref()
                .and_then(FolderHead::import_basis)
                .is_some_and(|basis| committed.as_deref() == Some(basis.commit.as_str()))
        {
            recovery.finish(data)?;
        }
        let rebuild_profile = head.map_or_else(
            || ExportProfile {
                include_notes: folder_profile.include_notes,
                origin_machine: recorded
                    .as_ref()
                    .and_then(|(_, previous)| previous.profile.origin_machine.clone()),
            },
            |head| head.profile,
        );
        Ok(FolderImportReceipt {
            route: match (rebuild, committed.is_some()) {
                (true, _) => "rebuild",
                (false, true) => "enrol",
                (false, false) => "enrol-unbound",
            },
            result: outcome.tasks,
            memories: outcome.memories,
            memory_partial: outcome.memory_partial,
            // Supplied histories belong to the commit only if the comparison
            // above verified them against its snapshot.
            incoming_memory_commit: committed.filter(|_| {
                outcome.memory_partial
                    && memories.is_some_and(|memory| {
                        require_matching_checkout || memory.supplied.is_none()
                    })
            }),
            rebuild_profile: Some(rebuild_profile),
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the incremental route's head and the memory component beside the import's own inputs"
    )]
    fn import_incremental(
        &self,
        data: &DataWorktree,
        id: &crate::ObjectId,
        head: &FolderHead,
        source: &FolderSource,
        rendering: &ExportProfile,
        dry_run: bool,
        memory: Option<&MemorySelection<'_>>,
        confirmation: Option<&FolderExportConfirmation>,
        resolution: Option<&TaskTextResolution>,
        comparisons: Option<&mut TaskComparisonOutput>,
        now: DateTime<Utc>,
    ) -> Result<FolderImportReceipt> {
        let (incoming, ignored_memories) = data.folder_import_tip(memory.is_some())?;
        if ignored_memories {
            return Err(ignored_memory_import());
        }
        let include_memories = memory.is_some();
        let recovery = crate::task_sync::data_worktree::saved_basis_import_command_for(
            include_memories,
            crate::task_sync::data_worktree::custom_branch_name(&data.reference),
        );
        let incoming = incoming.ok_or_else(|| {
            TaskSyncRefusal::CommitContextRequired.invalid(format!(
                "commit the merged folder in the data worktree before importing. An ordinary import requires the selected files to be committed. To import the complete folder, run `{recovery}` with your saved envelope",
            ))
        })?;
        let (resolved_parent, resolutions) = match resolution {
            Some(resolution) => {
                let (parent, overlaps) = parse_task_resolution(&incoming, resolution)?;
                (Some(parent), overlaps)
            }
            None => (None, BTreeMap::new()),
        };
        let select_memories = memory.is_some_and(|memory| memory.supplied.is_none());
        let (mut memories, mut memory_bytes) = match memory {
            Some(memory) if !select_memories => memory.read(data)?,
            _ => (Cow::Owned(BTreeMap::new()), 0),
        };
        if let Some(memory) = memory.filter(|_| select_memories) {
            memory.fence.validate(data)?;
        }
        let empty_options = BTreeMap::new();
        let memory_options = memory.map_or(&empty_options, |memory| memory.options);
        // A head with files an export wrote is never unchanged: when they were
        // discarded with no commit since, this import is what owes them again.
        // Selected memories are always imported.
        let same_tip = incoming == source.commit
            && resolutions.is_empty()
            && head.pending.is_empty()
            && !matches!(head.disk, FolderDisk::Written { .. });
        let selection =
            if !same_tip || select_memories || !memories.is_empty() || !memory_options.is_empty() {
                // Admit the exact incoming commit before reading selected bodies.
                data.check_commit(&incoming)?;
                let mut selection = self.select_import(
                    &data.checkout,
                    head,
                    source,
                    &incoming,
                    include_memories,
                    select_memories,
                    ImportRoute::Folder {
                        resolved_parent,
                        resolutions: &resolutions,
                    },
                    now,
                )?;
                if select_memories {
                    memories = Cow::Owned(std::mem::take(&mut selection.memories));
                    memory_bytes = selection.memory_bytes;
                }
                Some(selection)
            } else {
                None
            };
        if same_tip && memories.is_empty() && memory_options.is_empty() {
            if let Some(proof) = confirmation {
                self.lock_store_at(now)?.confirm_task_sync_folder_export(
                    proof,
                    dry_run,
                    include_memories,
                    now,
                    || {
                        data.check_head()?;
                        Self::require_legacy_checkout_not_behind_sync_ref(data)
                    },
                )?;
            } else {
                self.read_store_at(now)?.check_task_sync_folder_unchanged(
                    &self.project_id,
                    rendering,
                    id,
                    include_memories,
                )?;
                data.check_head()?;
            }
            return Ok(FolderImportReceipt {
                route: "unchanged",
                result: TaskSyncImportResult {
                    task_count: usize::try_from(source.task_count).unwrap_or(usize::MAX),
                    changed: false,
                    dry_run,
                    tasks: Vec::new(),
                },
                memories: Vec::new(),
                memory_partial: false,
                incoming_memory_commit: None,
                rebuild_profile: Some(head.profile.clone()),
            });
        }
        let selection = selection.context("incremental import selection is missing")?;
        let count = source
            .task_count
            .checked_sub(selection.removed)
            .and_then(|count| count.checked_add(selection.added))
            .ok_or_else(|| {
                TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
                    "the changed paths do not fit the recorded task count; run `{recovery}` with your saved envelope",
                ))
            })?;
        let normalize_task_bytes = || -> Result<u64> {
            let (paths, git_task_bytes, _) = data.committed_task_files(&incoming)?;
            let actual_tasks = paths
                .iter()
                .filter(|path| path.starts_with(".engram/tasks/"))
                .count();
            if u64::try_from(actual_tasks)? != count {
                return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                    .invalid(format!(
                        "the changed paths do not fit the recorded task count; run `{recovery}` with your saved envelope",
                    ))
                    .into());
            }
            Ok(git_task_bytes)
        };
        let mut normalized = false;
        let mut task_bytes = if let Some(bytes) = source
            .task_bytes
            .checked_sub(selection.bytes_before)
            .and_then(|bytes| bytes.checked_add(selection.bytes_after))
            .filter(|&bytes| count > 0 || bytes == 0)
        {
            bytes
        } else {
            // Pre-existing committed heads may have recorded CRLF checkout
            // lengths instead of raw Git blob sizes. Normalize from bounded
            // Git tree metadata without opening unrelated task bodies.
            normalized = true;
            normalize_task_bytes()?
        };
        // The folder the delta leads to stays within what the complete reader
        // would take, envelope, policy files and memory component included.
        if let Err(error) = directory::admit_folder_size(
            count,
            task_bytes
                .saturating_add(selection.metadata_bytes)
                .saturating_add(memory_bytes),
        ) {
            if !normalized
                && matches!(
                    error.downcast_ref::<crate::storage::StoreError>(),
                    Some(crate::storage::StoreError::TaskSyncRefused {
                        refusal: TaskSyncRefusal::DestinationTreeLimit,
                        ..
                    })
                )
            {
                task_bytes = normalize_task_bytes()?;
                directory::admit_folder_size(
                    count,
                    task_bytes
                        .saturating_add(selection.metadata_bytes)
                        .saturating_add(memory_bytes),
                )?;
            } else {
                return Err(error);
            }
        }
        // Every read above names the incoming commit by id. After the last
        // of them, that commit must still be the worktree's HEAD before its
        // outcome is recorded as the folder on disk.
        let actor = self.actor("task-sync:import", "import reported task planning state");
        let basis = if selection.legacy.is_some() {
            FolderDeltaBasis::Recovered
        } else {
            FolderDeltaBasis::Verified(&selection.prior_members)
        };
        let writes = selection.legacy.unwrap_or_default();
        let outcome = self
            .lock_store_at(now)?
            .apply_task_sync_folder_delta_with_confirmation(
                &FolderDeltaApply {
                    project: &self.project_id,
                    actor: &actor,
                    profile: rendering,
                    head: id,
                    incoming: FolderSource {
                        commit: incoming.clone(),
                        inventory_root: selection.root,
                        task_count: count,
                        task_bytes,
                    },
                    changes: &selection.changes,
                    shared: &writes.shared,
                    discarded: &writes.discarded,
                    written: &writes.written,
                    memories: &memories,
                    memory_options,
                    dry_run,
                    now,
                },
                confirmation,
                basis,
                include_memories,
                crate::task_sync::data_worktree::custom_branch_name(&data.reference),
                &resolutions,
                comparisons,
                &writes.uncertain_notes,
                &selection.selections,
                |_| {
                    data.check_head()?;
                    Self::require_legacy_checkout_not_behind_sync_ref(data)
                },
            )?;
        Ok(FolderImportReceipt {
            route: if outcome.head == *head {
                "unchanged"
            } else {
                "incremental"
            },
            result: outcome.result,
            memories: outcome.memories,
            memory_partial: outcome.memory_partial,
            // Only the committed selection proves the source of these histories.
            incoming_memory_commit: (outcome.memory_partial && select_memories).then_some(incoming),
            rebuild_profile: Some(outcome.head.profile),
        })
    }

    // Both readers include every pending path, even when Git reports no
    // change. Decide against the same incoming commit before taking the
    // writer lock. Keep the original delta for membership and byte counts.
    fn selection_holds(
        &self,
        repo: &Path,
        head: &FolderHead,
        delta: &git::VerifiedTaskDelta,
        retry_documents: &TaskChanges,
        now: DateTime<Utc>,
    ) -> Result<PendingSelections> {
        let pending: Vec<_> = head
            .pending
            .iter()
            .filter_map(|(&id, fingerprint)| fingerprint.as_ref().map(|_| id))
            .collect();
        if pending.is_empty() {
            return Ok(PendingSelections::default());
        }
        let store = self.read_store_at(now)?;
        let commits = store.pending_selection_commits(&head.project_id, &pending)?;
        let mut selections = PendingSelections::from_previous(
            commits.values().flatten().copied().collect(),
            head.pending
                .keys()
                .filter_map(|id| match delta.changed.get(id) {
                    Some(change) => change.before.as_ref(),
                    None => retry_documents.get(id).and_then(Option::as_ref),
                }),
        );
        let incoming = &delta.incoming_commit;
        let incoming_task = |task: &WorkId| {
            delta
                .changed
                .get(task)
                .map(|change| &change.after)
                .or_else(|| retry_documents.get(task))
                .context("missing pending task in committed folder comparison")
        };
        let mut by_base = BTreeMap::<String, Vec<WorkId>>::new();
        let mut missing = BTreeMap::new();
        let mut differing = BTreeMap::new();
        for (commit, tasks) in &commits {
            let Some(bases) =
                crate::task_sync::data_worktree::selection_bases(repo, commit, incoming)?
            else {
                // A failed ancestry lookup alone cannot distinguish a missing
                // object from a non-commit or an unreadable repository.
                let request = format!("{commit}\n");
                let missing = format!("{commit} missing\n");
                anyhow::ensure!(
                    git::batch_path_metadata(repo, request.as_bytes(), GIT_DEADLINE, 128)?
                        == missing.as_bytes(),
                    "selected commit {commit} could not be verified as absent"
                );
                for &task in tasks {
                    if let Some(document) = incoming_task(&task)?
                        && head.matches_pending_planning(document)?
                        && store.matches_original_selected_addition(
                            &head.project_id,
                            head.profile.include_notes,
                            commit,
                            document,
                        )?
                    {
                        // Let ordinary admission check the graph and preserve
                        // any local planning added after the selection.
                        continue;
                    }
                    selections.deferred.insert(task, format!("selected commit {commit} is unavailable and the incoming task does not establish the original selected addition. Recover the selected commit locally and retry sync"));
                }
                continue;
            };
            if bases.contains(commit) {
                continue;
            }
            if bases.contains(incoming) {
                for &task in tasks {
                    selections.deferred.insert(task, format!("this tip predates selected commit {commit}. Sync the branch containing the selection once published"));
                }
                continue;
            }
            let mut compare = Vec::new();
            for &task in tasks {
                match incoming_task(&task)? {
                    Some(doc) if head.matches_pending_planning(doc)? => continue,
                    Some(_) => {
                        differing.insert(task, commit);
                    }
                    None => {
                        missing.insert(task, commit);
                    }
                }
                compare.push(task);
            }
            if !compare.is_empty() {
                for base in bases {
                    by_base.entry(base).or_default().extend(&compare);
                }
            }
        }

        // Batch all selection groups that share a base. Any prior membership
        // proves a real removal. A different sibling version is safe only
        // when all best bases agree with the selection: otherwise the sibling
        // can still be carrying an older field from one of the other bases.
        let mut unchanged = BTreeSet::new();
        for (base, ids) in by_base {
            let members = git::read_tasks_at(repo, &head.project_id, &base, ids, GIT_DEADLINE)?;
            for (id, member) in members {
                if let Some(doc) = member {
                    if missing.remove(&id).is_some() {
                        continue;
                    }
                    if differing.contains_key(&id) && head.matches_pending_planning(&doc)? {
                        unchanged.insert(id);
                        continue;
                    }
                }
                if let Some(commit) = differing.remove(&id) {
                    selections.deferred.insert(id, format!("common base {base} does not carry the selected planning. Reconcile the branch containing {commit} with the incoming branch and retry sync"));
                }
            }
        }
        for (task, commit) in missing.into_iter().chain(differing) {
            if !unchanged.contains(&task) {
                selections.deferred.insert(task, format!("this history does not establish a successor to the selected planning. Reconcile the branch containing {commit} with the incoming branch and retry sync"));
            }
        }
        Ok(selections)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "shared selection entry point for verified and legacy Written incremental imports"
    )]
    fn select_import(
        &self,
        repo: &Path,
        head: &FolderHead,
        source: &FolderSource,
        incoming: &str,
        include_memories: bool,
        read_memories: bool,
        route: ImportRoute<'_>,
        now: DateTime<Utc>,
    ) -> Result<SelectedImport> {
        let empty = BTreeMap::new();
        let (resolved_parent, resolutions) = match route {
            ImportRoute::Sync(_) => (None, &empty),
            ImportRoute::Folder {
                resolved_parent,
                resolutions,
            } => (resolved_parent, resolutions),
        };
        let resolved_ids = resolutions.keys().copied().collect::<BTreeSet<_>>();
        let selection = git::FolderTaskSelection {
            held: None,
            resolutions: None,
            include_memories,
            read_memories,
        };
        if let FolderDisk::Written { from, files } = &head.disk {
            return self.select_legacy_tasks(
                repo,
                head,
                source,
                incoming,
                from,
                files,
                selection,
                resolved_parent,
                resolutions,
                now,
            );
        }
        let read = git::read_folder_task_delta(
            repo,
            &head.project_id,
            &source.commit,
            source.inventory_root,
            incoming,
            git::FolderTaskSelection {
                held: Some(&head.pending.keys().copied().collect()),
                resolutions: resolved_parent.map(|parent| (parent, &resolved_ids)),
                ..selection
            },
            GIT_DEADLINE,
        )?;
        for (id, overlap) in resolutions {
            anyhow::ensure!(
                read.resolved_parent.get(id) == Some(&overlap.incoming),
                "compared incoming task text for {} differs from its Git parent; compare again",
                id.0
            );
        }
        let delta = read.delta;
        let structural_changes = read.removed > 0
            || read.added > 0
            || delta
                .changed
                .values()
                .any(|change| match (&change.before, &change.after) {
                    (Some(before), Some(after)) => {
                        before.parent_id != after.parent_id
                            || before.prerequisites != after.prerequisites
                            || before.superseded_by != after.superseded_by
                            || before.child_requirement != after.child_requirement
                            || before.lifecycle != after.lifecycle
                            || before.blockers != after.blockers
                            || before.notes != after.notes
                            || before.decisions != after.decisions
                            || before.activity != after.activity
                    }
                    _ => true,
                });
        let selections = self.selection_holds(repo, head, &delta, &read.held, now)?;
        let (completion_choices, acceptance_choices) = match route {
            ImportRoute::Sync(sync_ref) => {
                let completion_choices = super::task_sync_completion::verified(
                    repo,
                    &self.project_id,
                    sync_ref,
                    &delta,
                )?;
                let mut acceptance_choices = super::task_sync_completion::verified_acceptance(
                    repo,
                    &self.project_id,
                    &delta,
                )?;
                let held_completed: BTreeMap<WorkId, &crate::task_sync::TaskDocument> = read
                    .held
                    .iter()
                    .filter(|(id, _)| !acceptance_choices.contains(id))
                    .filter_map(|(&id, doc)| {
                        let doc = doc.as_ref()?;
                        (doc.lifecycle == crate::WorkLifecycle::Completed).then_some((id, doc))
                    })
                    .collect();
                if !held_completed.is_empty() {
                    let store = self.read_store_at(now)?;
                    let mut held_changed = BTreeMap::new();
                    for (id, after) in held_completed {
                        let current = match store.get_work_item(id) {
                            Ok(current) => current,
                            Err(crate::storage::StoreError::WorkNotFound(_)) => continue,
                            Err(error) => return Err(error.into()),
                        };
                        if current.lifecycle == crate::WorkLifecycle::Completed
                            && (current.acceptance != after.acceptance
                                || current.acceptance_bindings != after.acceptance_bindings)
                        {
                            held_changed.insert(id, after);
                        }
                    }
                    if !held_changed.is_empty() {
                        acceptance_choices.extend(
                            super::task_sync_completion::verified_held_acceptance(
                                repo,
                                &self.project_id,
                                &delta.incoming_commit,
                                &held_changed,
                            )?,
                        );
                    }
                }
                (completion_choices, acceptance_choices)
            }
            ImportRoute::Folder { .. } => (BTreeMap::new(), BTreeSet::new()),
        };
        let mut changes = delta
            .changed
            .into_iter()
            .map(|(id, change)| (id, change.after))
            .collect::<TaskChanges>();
        changes.extend(read.held);
        changes.extend(read.resolved_incoming);
        Ok(SelectedImport {
            selections,
            root: delta.root,
            added: read.added,
            removed: read.removed,
            bytes_before: delta.bytes_before,
            bytes_after: delta.bytes_after,
            prior_members: read.prior_members,
            completion_choices,
            acceptance_choices,
            changes,
            legacy: None,
            memories: read.memories,
            memory_bytes: read.memory_bytes,
            metadata_bytes: read.metadata_bytes,
            structural_changes,
        })
    }

    /// An older Written head lacks a retained exact-commit proof. Recognise its
    /// published files by immutable history while keeping discarded writes owed.
    #[allow(
        clippy::too_many_arguments,
        reason = "legacy Written recovery inputs including resolutions and clock for unadmitted note checks"
    )]
    fn select_legacy_tasks(
        &self,
        repo: &Path,
        head: &FolderHead,
        source: &FolderSource,
        incoming: &str,
        from: &FolderSource,
        files: &BTreeMap<WorkId, Option<String>>,
        selection: git::FolderTaskSelection<'_>,
        resolved_parent: Option<&str>,
        resolutions: &BTreeMap<WorkId, &TaskTextOverlap>,
        now: DateTime<Utc>,
    ) -> Result<SelectedImport> {
        use super::task_sync_folder_export::written_fingerprint;

        let read = git::read_folder_task_delta(
            repo,
            &head.project_id,
            &source.commit,
            source.inventory_root,
            incoming,
            selection,
            GIT_DEADLINE,
        )?;
        let delta = read.delta;
        if let Some(expected_parent) = resolved_parent {
            git::require_sole_parent(&delta.incoming_object, expected_parent)?;
        }
        if source != from {
            git::read_rooted_task_diff(
                repo,
                &head.project_id,
                &from.commit,
                from.inventory_root,
                incoming,
                GIT_DEADLINE,
            )?
            .require_root(delta.root)?;
        }
        // Legacy reads fill both version maps for every selected ID, including
        // missing files. All later lookups come from these three sets.
        let selected = files
            .keys()
            .chain(head.exported.keys())
            .chain(head.pending.keys())
            .chain(resolutions.keys())
            .copied()
            .collect::<BTreeSet<_>>();
        let resolved_ids = resolutions.keys().copied().collect::<BTreeSet<_>>();
        let resolved_parent_arg = resolved_parent.map(|parent| (parent, &resolved_ids));
        let collect_historical = head.profile.include_notes || !files.is_empty();
        let versions = git::read_legacy_writes(
            repo,
            &head.project_id,
            &from.commit,
            incoming,
            files,
            &selected,
            resolved_parent_arg,
            collect_historical,
            GIT_DEADLINE,
        )?;
        for (id, overlap) in resolutions {
            anyhow::ensure!(
                versions.resolved_parent.get(id) == Some(&overlap.incoming),
                "compared incoming task text for {} differs from its Git parent; compare again",
                id.0
            );
        }
        let discarded = files
            .keys()
            .filter(|id| !versions.published.contains_key(id))
            .copied()
            .collect::<BTreeSet<_>>();
        let mut uncertain_notes = BTreeMap::<WorkId, BTreeSet<crate::ObjectId>>::new();
        if !discarded.is_empty() {
            let store = self.read_store_at(now)?;
            for &id in &discarded {
                let Some(historical_blobs) = versions.historical.get(&id) else {
                    continue;
                };
                if historical_blobs.is_empty() {
                    continue;
                }
                let local = store.task_sync_local_unadmitted_native_members(
                    &self.project_id,
                    id,
                    head.profile.include_notes,
                )?;
                if local.is_empty() {
                    continue;
                }
                let mut matched_unadmitted = BTreeSet::new();
                for bytes in historical_blobs {
                    if matched_unadmitted.len() >= local.len() {
                        break;
                    }
                    #[cfg(test)]
                    DISCARDED_WRITE_HISTORICAL_PARSES
                        .with(|count| count.set(count.get().saturating_add(1)));
                    // A malformed historical file cannot have been admitted as a
                    // task document. The selected tip is validated separately.
                    if let Ok(document) = crate::task_sync::parse::<TaskDocument>(bytes)
                        && document.id == id
                    {
                        if head.profile.include_notes {
                            for note in document.notes {
                                if local.contains(&note.id) {
                                    matched_unadmitted.insert(note.id);
                                }
                            }
                        }
                        for decision in document.decisions {
                            if local.contains(&decision.id) {
                                matched_unadmitted.insert(decision.id);
                            }
                        }
                    }
                }
                if !matched_unadmitted.is_empty() {
                    let current = versions.incoming.get(&id).and_then(Option::as_ref);
                    let current_ids: std::collections::HashSet<&crate::ObjectId> = current
                        .map_or_default(|task| {
                            task.notes
                                .iter()
                                .map(|present| &present.id)
                                .chain(task.decisions.iter().map(|present| &present.id))
                                .collect()
                        });
                    for note in matched_unadmitted {
                        if !current_ids.contains(&note) {
                            return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                                "unconfirmed local note or decision {} appeared in Git for task {}; restore it to the task file and import it before removing it in a later commit",
                                note.as_str(),
                                id.0
                            )).into());
                        }
                        uncertain_notes.entry(id).or_default().insert(note);
                    }
                }
            }
        }
        let mut shared = BTreeMap::new();
        let selections = self.selection_holds(repo, head, &delta, &versions.incoming, now)?;
        let mut written = versions.published;
        let mut changes = TaskChanges::new();
        let mut added = 0;
        let mut removed = 0;
        for (id, change) in delta.changed {
            match (&change.before, &change.after) {
                (None, Some(_)) => added += 1,
                (Some(_), None) => removed += 1,
                _ => {}
            }
            changes.insert(id, change.after);
        }
        for id in &discarded {
            let before = &versions.from[id];
            let after = &versions.incoming[id];
            if before == after {
                changes.remove(id);
                if let Some(document) = before {
                    shared.insert(*id, document.clone());
                }
            } else {
                changes.insert(*id, after.clone());
            }
            written.insert(*id, before.clone());
        }
        for (id, expected) in &head.exported {
            if let std::collections::btree_map::Entry::Vacant(entry) = written.entry(*id) {
                let before = &versions.from[id];
                if before.as_ref().map(written_fingerprint).transpose()? == *expected {
                    entry.insert(before.clone());
                }
            }
            if changes.contains_key(id) || head.pending.contains_key(id) || discarded.contains(id) {
                continue;
            }
            let after = &versions.incoming[id];
            if after.as_ref().map(written_fingerprint).transpose()? != *expected {
                changes.insert(*id, after.clone());
            } else if let Some(document) = after {
                shared.insert(*id, document.clone());
            }
        }
        for id in head.pending.keys().chain(resolutions.keys()) {
            changes
                .entry(*id)
                .or_insert_with(|| versions.incoming[id].clone());
        }
        Ok(SelectedImport {
            selections,
            root: delta.root,
            added,
            removed,
            bytes_before: delta.bytes_before,
            bytes_after: delta.bytes_after,
            prior_members: BTreeMap::new(),
            completion_choices: BTreeMap::new(),
            acceptance_choices: BTreeSet::new(),
            changes,
            legacy: Some(LegacyFolderWrites {
                shared,
                discarded,
                written,
                uncertain_notes,
            }),
            memories: read.memories,
            memory_bytes: read.memory_bytes,
            metadata_bytes: read.metadata_bytes,
            structural_changes: true,
        })
    }
}

fn parse_task_resolution<'a>(
    commit: &str,
    resolution: &'a TaskTextResolution,
) -> Result<(&'a str, BTreeMap<WorkId, &'a TaskTextOverlap>)> {
    anyhow::ensure!(
        commit == resolution.resolved_commit && !resolution.overlaps.is_empty(),
        "task resolution must name the exact checked-out commit and at least one task comparison"
    );
    let expected_parent = resolution.overlaps[0].incoming_commit.as_str();
    let mut overlaps = BTreeMap::new();
    for overlap in &resolution.overlaps {
        anyhow::ensure!(
            overlap.incoming_commit == expected_parent
                && overlaps.insert(overlap.task, overlap).is_none(),
            "task resolution must name each task once and use the resolved commit's sole parent as the compared input"
        );
    }
    Ok((expected_parent, overlaps))
}

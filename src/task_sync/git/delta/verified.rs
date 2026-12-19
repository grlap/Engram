//! One Git diff checked against a recorded inventory root, in place of a read
//! of every task at a commit.
//!
//! The base commit's root was verified when it was recorded, so the incoming
//! root follows from the changed paths alone: remove each changed path's old
//! member, add its new one. The body stream also carries held task documents
//! and any selected memory histories needed by this import.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use super::{
    BatchRefusal, MAX_DELTA_BYTES, Reader, decode_folder_basis, evidence_path, memory_path,
    nul_records, policy_path, query_error, task_path,
};
use crate::task_sync::{
    git::snapshot::memories::{MAX_TOTAL_BYTES, MemoryFiles},
    memories::KeyHistory,
};
use crate::{
    ProjectId, WorkId,
    task_sync::{
        self, ProjectDocument, TaskDocument, TaskSyncRefusal,
        directory::{self, FolderBasis},
        inventory::InventoryRoot,
    },
};

const MAX_CONFLICT_STAGE_BYTES: usize = 3 * directory::MAX_TREE_BYTES;
const MAX_RESOLUTION_REPLAY_BYTES: usize = MAX_CONFLICT_STAGE_BYTES + directory::MAX_TREE_BYTES;

/// One changed task path: its document at the base commit and at the
/// incoming one. A rename is a removal and an addition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedTask {
    pub before: Option<TaskDocument>,
    pub after: Option<TaskDocument>,
}

#[derive(serde::Serialize)]
pub(crate) struct GitTaskConflict {
    task: WorkId,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<String>,
    base: Option<String>,
    local: Option<String>,
    incoming: Option<String>,
    // When an interrupted private merge conflicts again on a held
    // task, the Git stages and SQLite comparison have distinct bases.
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<Box<GitTaskConflict>>,
}

#[derive(serde::Serialize)]
pub(crate) struct TerminalGitTaskConflict {
    task: WorkId,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<String>,
    operands_omitted: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<Box<TerminalGitTaskConflict>>,
}

impl GitTaskConflict {
    /// Returns an inline-safe metadata-only projection for terminal
    /// `git_task_conflicts=` output across every conflicting task (including
    /// legacy tasks and nested `held` comparisons), with zero payload sniffing
    /// and zero task document content (titles, outcomes, notes, or decision
    /// bodies). Exact operands remain in isolated conflict worktree files and
    /// explicit private `--comparison-dir` output.
    pub(crate) fn for_terminal_json(&self) -> TerminalGitTaskConflict {
        TerminalGitTaskConflict {
            task: self.task,
            reason: self.reason.clone(),
            field: self.field.clone(),
            operands_omitted: "metadata_only",
            held: self
                .held
                .as_deref()
                .map(Self::for_terminal_json)
                .map(Box::new),
        }
    }

    /// Combine a typed completed-task refusal with an optional coexisting
    /// static non-typed blocker detail on the same task without duplicating
    /// reason codes or field tokens.
    pub(crate) fn combine_refusal_labels(
        kind: crate::storage::CompletedTaskConflictKind,
        other: Option<&crate::storage::TaskSyncBlockerDetail>,
    ) -> (String, String) {
        let mut reasons: Vec<&str> = Vec::new();
        let mut fields: Vec<&str> = Vec::new();
        if let Some(other) = other {
            for r in other.reason.split(',') {
                if !r.is_empty() && !reasons.contains(&r) {
                    reasons.push(r);
                }
            }
            if let Some(of) = &other.field {
                for f in of.split(',') {
                    if !f.is_empty() && !fields.contains(&f) {
                        fields.push(f);
                    }
                }
            }
        }
        for r in kind.code().split(',') {
            if !r.is_empty() && !reasons.contains(&r) {
                reasons.push(r);
            }
        }
        for f in kind.field_label().split(',') {
            if !f.is_empty() && !fields.contains(&f) {
                fields.push(f);
            }
        }
        (reasons.join(","), fields.join(","))
    }

    /// Annotate comparison rows with their exact typed completed-task refusal
    /// code and field label while leaving unrelated rows untouched.
    pub(crate) fn annotate_completed_refusals(
        tasks: &mut [Self],
        kinds: &BTreeMap<WorkId, crate::storage::CompletedTaskConflictKind>,
    ) {
        let empty = BTreeMap::new();
        Self::annotate_completed_and_other_refusals(tasks, kinds, &empty);
    }

    /// Annotate comparison rows with both typed completed-task refusal metadata
    /// and any coexisting static non-typed blocker classifications so opening
    /// and redisplay preserve both blockers on the same or separate tasks.
    pub(crate) fn annotate_completed_and_other_refusals(
        tasks: &mut [Self],
        kinds: &BTreeMap<WorkId, crate::storage::CompletedTaskConflictKind>,
        other_blockers: &BTreeMap<WorkId, crate::storage::TaskSyncBlockerDetail>,
    ) {
        for row in tasks {
            match (kinds.get(&row.task), other_blockers.get(&row.task)) {
                (Some(&kind), other) => {
                    let (reason, field) = Self::combine_refusal_labels(kind, other);
                    row.reason = Some(reason);
                    row.field = Some(field);
                }
                (None, Some(detail)) => {
                    row.reason = Some(detail.reason.clone());
                    row.field.clone_from(&detail.field);
                }
                (None, None) => {}
            }
        }
    }

    /// A clean text merge can still violate a document constraint (e.g.
    /// criterion positions) or a relationship between tasks. There are no
    /// unmerged stages, so compare the parents to their base in batches.
    pub(crate) fn validation_inputs(
        repo: &Path,
        project: &ProjectId,
        base: &str,
        local: &str,
        incoming: &str,
        paths: &BTreeSet<String>,
        required_tasks: &BTreeSet<WorkId>,
    ) -> Result<Vec<Self>> {
        Self::comparison_inputs(repo, project, Some(base), local, incoming, paths, |id| {
            required_tasks.contains(&id)
        })
    }

    pub(crate) fn validation_inputs_optional_base(
        repo: &Path,
        project: &ProjectId,
        base: Option<&str>,
        local: &str,
        incoming: &str,
        paths: &BTreeSet<String>,
        required_tasks: &BTreeSet<WorkId>,
    ) -> Result<Vec<Self>> {
        Self::comparison_inputs(repo, project, base, local, incoming, paths, |id| {
            required_tasks.contains(&id)
        })
    }

    // Every selected task is an explicit decision, even if the peer
    // advanced again and now agrees with one of the earlier operands.
    pub(crate) fn held_inputs(
        repo: &Path,
        project: &ProjectId,
        base: &str,
        local: &str,
        incoming: &str,
        paths: &BTreeSet<String>,
    ) -> Result<Vec<Self>> {
        Self::comparison_inputs(repo, project, Some(base), local, incoming, paths, |_| true)
    }

    fn comparison_inputs(
        repo: &Path,
        project: &ProjectId,
        base: Option<&str>,
        local: &str,
        incoming: &str,
        paths: &BTreeSet<String>,
        required: impl Fn(WorkId) -> bool,
    ) -> Result<Vec<Self>> {
        let ids = paths
            .iter()
            .map(|path| task_path(path))
            .collect::<Result<Vec<_>>>()?;
        let read = |commit| {
            read_tasks_at(
                repo,
                project,
                commit,
                ids.iter().copied(),
                crate::operation_time::MINIMUM,
            )
        };
        let local = read(local)?;
        let incoming = read(incoming)?;
        let base: BTreeMap<WorkId, Option<TaskDocument>> = match base {
            Some(commit) => read(commit)?,
            None => ids.iter().copied().map(|id| (id, None)).collect(),
        };
        let render =
            |doc: &Option<TaskDocument>| doc.as_ref().map(serde_json::to_string_pretty).transpose();
        base.into_iter()
            .filter(|(id, before)| {
                required(*id)
                    || match (&local[id], &incoming[id]) {
                        (Some(a), Some(b)) => {
                            // Include any task edited on both sides. One-sided
                            // changes can also interact via edges or shared IDs.
                            before.as_ref().is_none_or(|old| a != old && b != old)
                                || a.parent_id != b.parent_id
                                || a.child_requirement != b.child_requirement
                                || a.prerequisites != b.prerequisites
                                || a.superseded_by != b.superseded_by
                                || a.lifecycle != b.lifecycle
                                || a.blockers != b.blockers
                                || a.external_ref != b.external_ref
                                || a.notes != b.notes
                                || a.decisions != b.decisions
                                || a.activity != b.activity
                        }
                        _ => true,
                    }
            })
            .map(|(task, before)| {
                Ok(Self {
                    task,
                    reason: None,
                    field: None,
                    base: render(&before)?,
                    local: render(&local[&task])?,
                    incoming: render(&incoming[&task])?,
                    held: None,
                })
            })
            .collect()
    }

    pub(crate) fn attach_held_inputs(stages: &mut [Self], inputs: Vec<Self>) -> Result<()> {
        let mut held: BTreeMap<_, _> = inputs.into_iter().map(|row| (row.task, row)).collect();
        for stage in stages {
            stage.held = held.remove(&stage.task).map(Box::new);
        }
        ensure!(held.is_empty(), "missing private stages for a held task");
        Ok(())
    }

    pub(crate) fn path(&self) -> String {
        format!(".engram/tasks/{}.json", self.task.0)
    }

    /// Index `(local, incoming)` task text once by UUID so multi-task refusal
    /// checks and marker materialization run in O(N log N) rather than O(K*N).
    pub(crate) fn parent_text_by_task(rows: &[Self]) -> BTreeMap<WorkId, (&str, &str)> {
        rows.iter()
            .filter_map(|row| Some((row.task, (row.local.as_deref()?, row.incoming.as_deref()?))))
            .collect()
    }

    /// Check both original Git stages and the selected document against
    /// the same base, including when Git synthesized it.
    pub(crate) fn permits_title_choice(
        &self,
        project: &ProjectDocument,
        selected: &TaskDocument,
    ) -> bool {
        let read =
            |text: Option<&str>| resolution_proof_document(project, self.task, text?.as_bytes());
        let (Some(base), Some(local), Some(incoming)) = (
            read(self.base.as_deref()),
            read(self.local.as_deref()),
            read(self.incoming.as_deref()),
        ) else {
            return false;
        };
        task_sync::folder_plan::same_open_planning_except_title(&base, &local)
            && task_sync::folder_plan::same_open_planning_except_title(&base, &incoming)
            && task_sync::folder_plan::same_open_planning_except_title(&base, selected)
    }
}

/// Read the exact task blobs named by the unmerged index stages strictly
/// through `merge_env`'s isolated Git environment without ambient repository
/// discovery. The stage IDs also identify the base when Git synthesized it from
/// multiple ancestors.
pub(crate) async fn read_unmerged_task_text_in_env(
    merge_env: &crate::task_sync::data_worktree::IsolatedMergeEnv,
) -> Result<Vec<GitTaskConflict>> {
    let raw = super::super::ordinary::checked(
        merge_env.work_tree_command(&["ls-files", "--unmerged", "-z", "--", ".engram/tasks"])?,
        "list unmerged task conflict stages",
    )
    .await?;
    let mut stages = Vec::new();
    for record in nul_records(&raw)? {
        let (header, path) = record
            .split_once('\t')
            .context("invalid Git conflict stage entry")?;
        let (index, oid) = task_conflict_stage(header)?;
        stages.push((task_path(path)?, index, oid, path));
    }
    if stages.is_empty() {
        return Ok(Vec::new());
    }
    let wanted = stages
        .iter()
        .map(|&(_, _, oid, path)| (oid, path))
        .collect::<Vec<_>>();
    let input = super::blob_input(&wanted)?;
    let refuse = |refusal: BatchRefusal<'_>| conflict_stage_refusal(&refusal);
    let max_total = MAX_CONFLICT_STAGE_BYTES;
    let header_budget = wanted
        .len()
        .checked_mul(128)
        .context("Git conflict stage count overflow")?;

    // Check every stage's object type and size before reading blob bodies.
    let sizes_output = super::super::ordinary::checked_with_stdin_limit(
        merge_env.command(&["cat-file", "--batch-check"], false)?,
        &input,
        u64::try_from(header_budget)?,
        "inspect unmerged task conflict stage sizes",
    )
    .await?;
    let mut checked_total = 0_usize;
    let mut rest = sizes_output.as_slice();
    for &(oid, path) in &wanted {
        let end = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(|| super::malformed_batch(path))?;
        let size = super::blob_size(&rest[..end], oid, path, &refuse)?;
        if size as u64 > directory::MAX_FILE_BYTES {
            return Err(refuse(BatchRefusal::File(path)));
        }
        checked_total = checked_total.saturating_add(size);
        if checked_total > max_total {
            return Err(refuse(BatchRefusal::Total));
        }
        rest = &rest[end + 1..];
    }
    ensure!(
        rest.is_empty(),
        "local Git cat-file returned more conflict stage headers than asked"
    );

    let body_budget = checked_total
        .checked_add(header_budget)
        .context("Git conflict stage byte budget overflow")?;
    let batch_output = super::super::ordinary::checked_with_stdin_limit(
        merge_env.command(&["cat-file", "--batch"], false)?,
        &input,
        u64::try_from(body_budget)?,
        "read unmerged task conflict stage blobs",
    )
    .await?;
    let mut blobs = Vec::with_capacity(wanted.len());
    let mut total = 0_usize;
    let mut rest = batch_output.as_slice();
    for &(oid, path) in &wanted {
        let malformed = || super::malformed_batch(path);
        let end = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(malformed)?;
        let size = super::blob_size(&rest[..end], oid, path, &refuse)?;
        if size as u64 > directory::MAX_FILE_BYTES {
            return Err(refuse(BatchRefusal::File(path)));
        }
        total = total.saturating_add(size);
        if total > max_total {
            return Err(refuse(BatchRefusal::Total));
        }
        let body = rest.get(end + 1..end + 1 + size).ok_or_else(malformed)?;
        if rest.get(end + 1 + size) != Some(&b'\n') {
            return Err(malformed().into());
        }
        blobs.push(body.to_vec());
        rest = &rest[end + 2 + size..];
    }
    ensure!(
        rest.is_empty(),
        "local Git cat-file returned more conflict stage blobs than asked"
    );

    Ok(conflict_stage_rows(
        stages
            .into_iter()
            .zip(blobs)
            .map(|((task, index, _, _), text)| (task, index, text)),
    )?
    .into_values()
    .collect())
}

fn task_conflict_stage(header: &str) -> Result<(usize, &str)> {
    let mut fields = header.split(' ');
    ensure!(
        fields.next() == Some("100644"),
        "invalid task conflict stage"
    );
    let oid = fields.next().context("missing task conflict stage blob")?;
    task_sync::ledger::oid(oid)?;
    let index = match fields.next() {
        Some("1") => 0,
        Some("2") => 1,
        Some("3") => 2,
        _ => anyhow::bail!("invalid Git conflict stage number"),
    };
    ensure!(fields.next().is_none(), "invalid task conflict stage");
    Ok((index, oid))
}

fn conflict_stage_refusal(refusal: &BatchRefusal<'_>) -> anyhow::Error {
    match refusal {
        BatchRefusal::File(path) => {
            anyhow::anyhow!("Git conflict stage for {path} exceeds the task file limit")
        }
        BatchRefusal::Missing(path) => {
            anyhow::anyhow!("a Git conflict stage blob for {path} is missing")
        }
        BatchRefusal::Output | BatchRefusal::Total => {
            anyhow::anyhow!("Git task conflict stages exceed the combined three-folder byte limit")
        }
    }
}

fn conflict_stage_rows(
    stages: impl IntoIterator<Item = (WorkId, usize, Vec<u8>)>,
) -> Result<BTreeMap<WorkId, GitTaskConflict>> {
    let mut tasks = BTreeMap::<WorkId, [Option<String>; 3]>::new();
    for (task, index, text) in stages {
        let slot = &mut tasks.entry(task).or_default()[index];
        ensure!(slot.is_none(), "duplicate Git task conflict stage");
        *slot = Some(String::from_utf8(text).context("invalid UTF-8 task conflict stage")?);
    }
    Ok(tasks
        .into_iter()
        .map(|(task, [base, local, incoming])| {
            (
                task,
                GitTaskConflict {
                    task,
                    reason: None,
                    field: None,
                    base,
                    local,
                    incoming,
                    held: None,
                },
            )
        })
        .collect())
}

/// The changed tasks between two commits and the incoming root they imply.
#[derive(Clone, Debug)]
pub struct VerifiedTaskDelta {
    pub base_commit: String,
    pub incoming_commit: String,
    /// The exact base and incoming commit objects that were read.
    pub base_object: super::super::CommitObject,
    pub incoming_object: super::super::CommitObject,
    /// The base envelope as written; its embedded basis is not trusted.
    pub base: FolderBasis,
    /// The incoming envelope as written; its embedded basis is not trusted.
    pub incoming: FolderBasis,
    /// Every task path the diff names, also one whose bytes decode the same.
    pub changed: BTreeMap<WorkId, ChangedTask>,
    /// The recorded base root with every change applied.
    pub root: InventoryRoot,
    /// The stored bytes of the changed task files at the base commit and at
    /// the incoming one, as Git holds them, not their re-encoded length.
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Read the task changes from `base` to `incoming` and the inventory root
/// they imply from `base_root`. `base` must be an ancestor of `incoming`, so
/// a force-moved branch refuses even when its contents match. One deadline
/// bounds every Git query of the read.
///
/// # Errors
/// Refuses a missing or non-commit selection, a non-descendant or
/// unprovable history, a changed disclosure, unsafe paths or modes,
/// malformed documents, the byte bound and bounded Git failures.
pub fn read_verified_task_delta(
    repository: &Path,
    project: &ProjectId,
    base: &str,
    base_root: InventoryRoot,
    incoming: &str,
    deadline: Duration,
) -> Result<VerifiedTaskDelta> {
    read(
        repository, project, base, base_root, incoming, deadline, true, None,
    )
    .map(|read| read.delta)
}

/// The same rooted read between two exact commits whose ancestry is not part
/// of the question, such as an original publication and the merge resolving
/// it. Only the root arithmetic and the selected blobs are checked.
///
/// # Errors
/// Refuses as [`read_verified_task_delta`] does, except for history.
pub fn read_rooted_task_diff(
    repository: &Path,
    project: &ProjectId,
    base: &str,
    base_root: InventoryRoot,
    incoming: &str,
    deadline: Duration,
) -> Result<VerifiedTaskDelta> {
    read(
        repository, project, base, base_root, incoming, deadline, false, None,
    )
    .map(|read| read.delta)
}

type HeldTasks = BTreeMap<WorkId, Option<TaskDocument>>;

pub(crate) struct FolderTaskDelta {
    /// The rooted comparison over the exact selected Git blobs.
    pub(crate) delta: VerifiedTaskDelta,
    pub(crate) held: HeldTasks,
    /// Explicitly resolved tasks omitted from the basis-to-tip diff, read in
    /// the same stream from the incoming tree.
    pub(crate) resolved_incoming: HeldTasks,
    /// Compared parent documents for explicit `--task-resolution` operands,
    /// read in the same stream from the resolved commit's sole parent tree.
    pub(crate) resolved_parent: HeldTasks,
    /// Exact old Git leaves that must agree with the keyed SQLite baseline.
    /// Held tasks already have separate admission and can differ there.
    pub(crate) prior_members: BTreeMap<WorkId, [u8; 32]>,
    pub(crate) added: u64,
    pub(crate) removed: u64,
    pub(crate) memories: BTreeMap<String, KeyHistory>,
    pub(crate) memory_bytes: u64,
    pub(crate) metadata_bytes: u64,
}

pub(crate) struct FolderTaskSelection<'a> {
    pub(crate) held: Option<&'a BTreeSet<WorkId>>,
    /// Optional `(expected_parent_commit, resolved_task_ids)` for explicit
    /// `--task-resolution` operands verified in the shared stream.
    pub(crate) resolutions: Option<(&'a str, &'a BTreeSet<WorkId>)>,
    /// The profile chosen by the caller, even if it supplied the histories.
    pub(crate) include_memories: bool,
    pub(crate) read_memories: bool,
}

/// The ordinary import also retries held candidates from the selected tip.
/// Their bodies share the changed paths' stream. The writer checks the
/// exact prior Git leaves against its keyed admission baseline.
pub(crate) fn read_folder_task_delta(
    repository: &Path,
    project: &ProjectId,
    base: &str,
    base_root: InventoryRoot,
    incoming: &str,
    selection: FolderTaskSelection<'_>,
    deadline: Duration,
) -> Result<FolderTaskDelta> {
    read(
        repository,
        project,
        base,
        base_root,
        incoming,
        deadline,
        true,
        Some(selection),
    )
}

/// Verify that a resolved commit has `expected_parent` as its sole parent.
pub(crate) fn require_sole_parent<'a>(
    commit: &'a super::super::CommitObject,
    expected_parent: &str,
) -> Result<&'a str> {
    let [parent] = commit.parents.as_slice() else {
        return Err(TaskSyncRefusal::CommitContextRequired
            .invalid(
                "the resolved task commit must have exactly one parent, the compared incoming commit",
            )
            .into());
    };
    anyhow::ensure!(
        parent == expected_parent,
        "task resolution must name each task once and use the resolved commit's sole parent as the compared input"
    );
    Ok(parent.as_str())
}

#[cfg(test)]
thread_local! {
    static SELECTION_GROUP_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_DELTA_BYTES) };
}

fn selection_group_limit() -> usize {
    #[cfg(test)]
    {
        SELECTION_GROUP_LIMIT.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        MAX_DELTA_BYTES
    }
}

fn check_selection_limit(
    total: &mut usize,
    add: usize,
    limit: usize,
    label: &str,
    recovery: &str,
) -> Result<()> {
    *total = total.saturating_add(add);
    anyhow::ensure!(
        *total <= limit,
        TaskSyncRefusal::DestinationTreeLimit.invalid(format!(
            "the {label} exceed the Git delta byte bound; run `{recovery}` with your saved envelope"
        ))
    );
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "exact Git delta inputs and the held candidates for folder import"
)]
fn read(
    repository: &Path,
    project: &ProjectId,
    base: &str,
    base_root: InventoryRoot,
    incoming: &str,
    deadline: Duration,
    ancestry: bool,
    selection: Option<FolderTaskSelection<'_>>,
) -> Result<FolderTaskDelta> {
    let _warning = crate::operation_time::Warning::start("Git verified task delta read");
    let reader = Reader::bounded(repository, project, deadline)?;
    let recovery = task_sync::data_worktree::saved_basis_import_command(
        selection
            .as_ref()
            .is_some_and(|selection| selection.include_memories),
    );
    let base_object =
        reader.commit_object_with_recovery(base, "recorded source", Some(recovery))?;
    let incoming_object =
        reader.commit_object_with_recovery(incoming, "incoming", Some(recovery))?;
    let resolved_parent_selection = match selection
        .as_ref()
        .and_then(|selection| selection.resolutions)
    {
        Some((expected_parent, ids)) => {
            require_sole_parent(&incoming_object, expected_parent)?;
            let parent_tree = reader.commit_tree(expected_parent, "compared incoming")?;
            Some((parent_tree, ids))
        }
        None => None,
    };
    if ancestry {
        require_ancestor(&reader, base, incoming, recovery)?;
    }
    let folder_held = selection.as_ref().and_then(|selection| selection.held);
    let count_metadata_bytes = selection.is_some();
    let read_memories = selection.is_some_and(|selection| selection.read_memories);
    let base_envelope = reader.folder_envelope(&base_object.tree)?;
    let (incoming_envelope, memory_root, metadata_bytes) =
        reader.folder_metadata(&incoming_object.tree, read_memories, count_metadata_bytes)?;
    let mut tasks = Vec::new();
    let mut policies = Vec::new();
    for change in reader.folder_changes(base, incoming)? {
        if policy_path(&change.path) {
            policies.push(change);
            continue;
        }
        if change.path == ".engram/project.json"
            || evidence_path(&change.path)
            || memory_path(&change.path, false)
        {
            continue;
        }
        tasks.push((task_path(&change.path)?, change));
    }
    let mut held = folder_held
        .into_iter()
        .flatten()
        .map(|&id| (id, None))
        .collect::<HeldTasks>();
    let retry_held = !held.is_empty();
    let mut resolved_incoming = resolved_parent_selection
        .as_ref()
        .map_or_default(|(_, ids)| ids.iter().map(|&id| (id, None)).collect::<HeldTasks>());
    for (id, _) in &tasks {
        held.remove(id);
        resolved_incoming.remove(id);
    }
    for id in held.keys() {
        resolved_incoming.remove(id);
    }
    let mut retry_ids = held.keys().copied().collect::<BTreeSet<_>>();
    retry_ids.extend(resolved_incoming.keys().copied());
    let retry_entries = if retry_held || resolved_parent_selection.is_some() {
        list_selected(&reader, &incoming_object.tree, &retry_ids, &held)?
    } else {
        Vec::new()
    };
    let resolved_parent_entries = match resolved_parent_selection.as_ref() {
        Some((parent_tree, ids)) => list_selected(&reader, parent_tree, ids, &BTreeMap::new())?,
        None => Vec::new(),
    };
    let mut resolved_parent = resolved_parent_selection
        .as_ref()
        .map_or_default(|(_, ids)| ids.iter().map(|&id| (id, None)).collect::<HeldTasks>());
    // Validate changed policy files under the same bound as the other
    // selected objects, without a second launch.
    let mut wanted = vec![
        (base_envelope.oid.as_str(), ".engram/project.json"),
        (incoming_envelope.oid.as_str(), ".engram/project.json"),
    ];
    wanted.extend(
        policies
            .iter()
            .filter(|change| change.status != "D")
            .map(|change| (change.new_oid.as_str(), change.path.as_str())),
    );
    let task_start = wanted.len();
    for (_, change) in &tasks {
        if change.status != "A" {
            wanted.push((change.old_oid.as_str(), change.path.as_str()));
        }
        if change.status != "D" {
            wanted.push((change.new_oid.as_str(), change.path.as_str()));
        }
    }
    wanted.extend(
        retry_entries
            .iter()
            .map(|(_, entry)| (entry.oid.as_str(), entry.name.as_str())),
    );
    wanted.extend(
        resolved_parent_entries
            .iter()
            .map(|(_, entry)| (entry.oid.as_str(), entry.name.as_str())),
    );
    let memory_start = wanted.len();
    let memory_files = memory_root
        .as_ref()
        .map(|root| MemoryFiles::list(&reader, root))
        .transpose()?
        .unwrap_or_default();
    wanted.extend(memory_files.wanted());
    // The changed old/new files keep their existing delta byte limit.
    // Outstanding held candidates and explicit resolution operands share the
    // stream, each under its separate folder bound.
    let group_limit = selection_group_limit();
    let metadata_limit = task_start * usize::try_from(task_sync::directory::MAX_FILE_BYTES)?;
    let retry_limit = if retry_entries.is_empty() {
        0
    } else {
        group_limit
    };
    let resolved_parent_limit = if resolved_parent_entries.is_empty() {
        0
    } else {
        group_limit
    };
    let has_memory_bodies = wanted.len() > memory_start;
    let memory_limit = if has_memory_bodies {
        MAX_TOTAL_BYTES
    } else {
        0
    };
    let stderr_policy = if has_memory_bodies {
        super::super::QueryStderrPolicy::RequireEmpty
    } else {
        super::super::QueryStderrPolicy::ErrorOnly
    };
    let mut bodies = reader.blobs_with_limit_and_stderr(
        &wanted,
        metadata_limit + group_limit + retry_limit + resolved_parent_limit + memory_limit,
        recovery,
        stderr_policy,
    )?;
    let old = decode_folder_basis(&bodies[0], project)?;
    let new = decode_folder_basis(&bodies[1], project)?;
    anyhow::ensure!(
        memory_root.is_none() || new.memory_capable,
        "memory Git tree requires its advertised project capability"
    );
    let (memories, memory_bytes) = memory_files.decode(bodies.split_off(memory_start), project)?;
    if old.profile.include_notes != new.profile.include_notes {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid(format!(
                "task commit delta note selection differs from its prior basis; run `{recovery}` with your saved envelope"
            ))
            .into());
    }
    let mut bytes_before = 0_u64;
    let mut changed_bytes = 0_usize;
    let mut blobs = bodies.into_iter().skip(task_start);
    let mut next = |id| -> Result<(TaskDocument, u64)> {
        let bytes = blobs
            .next()
            .ok_or_else(|| anyhow::anyhow!("batched blob read returned too few objects"))?;
        check_selection_limit(
            &mut changed_bytes,
            bytes.len(),
            group_limit,
            "changed task files",
            recovery,
        )?;
        Ok((document(&bytes, id)?, u64::try_from(bytes.len())?))
    };
    let mut bytes_after = 0_u64;
    let mut changed = BTreeMap::new();
    let mut prior_members = BTreeMap::new();
    let mut added = 0;
    let mut removed = 0;
    let mut root = base_root;
    for (id, change) in tasks {
        let before = if change.status == "A" {
            added += 1;
            None
        } else {
            let (document, size) = next(id)?;
            bytes_before += size;
            Some(document)
        };
        let after = if change.status == "D" {
            removed += 1;
            None
        } else {
            let (document, size) = next(id)?;
            bytes_after += size;
            Some(document)
        };
        if let Some(before) = &before {
            let leaf = task_sync::inventory::leaf(before)?;
            if folder_held.is_some_and(|held| !held.contains(&id)) {
                prior_members.insert(id, leaf);
            }
            root = root.sub(&leaf);
        }
        if let Some(after) = &after {
            root = root.including(after)?;
        }
        changed.insert(id, ChangedTask { before, after });
    }
    let mut retry_bytes = 0_usize;
    for (id, _) in retry_entries {
        let bytes = blobs
            .next()
            .ok_or_else(|| anyhow::anyhow!("batched blob read returned too few objects"))?;
        check_selection_limit(
            &mut retry_bytes,
            bytes.len(),
            group_limit,
            "held or resolved task files",
            recovery,
        )?;
        let doc = document(&bytes, id)?;
        if let std::collections::btree_map::Entry::Occupied(mut entry) = held.entry(id) {
            entry.insert(Some(doc));
        } else {
            resolved_incoming.insert(id, Some(doc));
        }
    }
    let mut resolved_parent_bytes = 0_usize;
    for (id, _) in resolved_parent_entries {
        let bytes = blobs
            .next()
            .ok_or_else(|| anyhow::anyhow!("batched blob read returned too few objects"))?;
        check_selection_limit(
            &mut resolved_parent_bytes,
            bytes.len(),
            group_limit,
            "compared parent task files",
            recovery,
        )?;
        resolved_parent.insert(id, Some(document(&bytes, id)?));
    }
    let project_document = task_sync::ProjectDocument {
        format: task_sync::FORMAT.into(),
        project_id: project.clone(),
        notes_included: new.profile.include_notes,
    };
    task_sync::validate_selected_documents(
        &project_document,
        changed
            .values()
            .filter_map(|task| task.after.as_ref())
            .chain(held.values().flatten())
            .chain(resolved_incoming.values().flatten()),
    )
    .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok(FolderTaskDelta {
        delta: VerifiedTaskDelta {
            base_commit: base.into(),
            incoming_commit: incoming.into(),
            base_object,
            incoming_object,
            base: old,
            incoming: new,
            changed,
            root,
            bytes_before,
            bytes_after,
        },
        held,
        resolved_incoming,
        resolved_parent,
        prior_members,
        added,
        removed,
        memories,
        memory_bytes: u64::try_from(memory_bytes)?,
        metadata_bytes,
    })
}

fn list_selected(
    reader: &Reader<'_>,
    tree: &str,
    ids: &BTreeSet<WorkId>,
    held: &HeldTasks,
) -> Result<Vec<(WorkId, super::Entry)>> {
    let names = ids
        .iter()
        .map(|id| (format!(".engram/tasks/{}.json", id.0), *id))
        .collect::<BTreeMap<_, _>>();
    let entries = super::parse_entries(&reader.listing(&[
        "ls-tree",
        "-r",
        "-t",
        "-z",
        tree,
        "--",
        ".engram/tasks",
    ])?)?;
    let mut selected = Vec::new();
    for entry in entries {
        if let Some(&id) = names.get(&entry.name) {
            if entry.mode != "100644" || entry.kind != "blob" {
                let message = if held.contains_key(&id) {
                    "held task path must name an ordinary blob"
                } else {
                    "task snapshot requires ordinary task blobs"
                };
                return Err(TaskSyncRefusal::DestinationNotFile.invalid(message).into());
            }
            selected.push((id, entry));
        }
    }
    Ok(selected)
}

impl VerifiedTaskDelta {
    /// Require the root this delta implies to be the one an exchange declared.
    ///
    /// # Errors
    /// Refuses a different root by name.
    pub fn require_root(&self, declared: InventoryRoot) -> Result<()> {
        if self.root != declared {
            return Err(TaskSyncRefusal::InventoryRootMismatch
                .invalid(format!(
                    "the Git delta from {} to {} implies inventory root {}, not the declared {declared}; import the complete folder with `--rebuild`",
                    self.base_commit, self.incoming_commit, self.root
                ))
                .into());
        }
        Ok(())
    }
}

/// Read selected task documents at one commit by path. The map contains
/// every requested ID, with `None` for an absent file. Only the named
/// paths are listed and opened, never the whole tree.
///
/// # Errors
/// Refuses a missing commit, unsafe modes, malformed documents, the byte
/// bound and bounded Git failures.
pub fn read_tasks_at(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    ids: impl IntoIterator<Item = WorkId>,
    deadline: Duration,
) -> Result<BTreeMap<WorkId, Option<TaskDocument>>> {
    Ok(
        read_tasks_with_sizes_at(repository, project, commit, ids, deadline)?
            .into_iter()
            .map(|(id, entry)| (id, entry.map(|(doc, _)| doc)))
            .collect(),
    )
}

#[derive(Default)]
pub(crate) struct ResolutionMergeTasks {
    pub(crate) stages: BTreeMap<WorkId, GitTaskConflict>,
    pub(crate) automatic: BTreeMap<WorkId, Option<TaskDocument>>,
    stage_bytes: usize,
}

impl ResolutionMergeTasks {
    pub(crate) fn read_automatic_at(
        &mut self,
        repository: &Path,
        project: &ProjectDocument,
        commit: &str,
        ids: &BTreeSet<WorkId>,
    ) -> Result<()> {
        // The combined source was admitted for opening an editor. Its
        // automatic rows may be larger in aggregate than the final choice.
        let expansion = usize::try_from(task_sync::data_worktree::CONFLICT_OPEN_EXPANSION_FACTOR)?;
        // The held editor already retains its replayed stages while reading
        // the automatic rows from the combined source.
        let limit = (directory::MAX_TREE_BYTES * expansion)
            .min(MAX_RESOLUTION_REPLAY_BYTES - self.stage_bytes);
        self.automatic = read_resolution_task_proof_at(repository, project, commit, ids, limit)?;
        Ok(())
    }
}

/// Optional originals for judging a live-title choice. A malformed document
/// cannot establish eligibility, and an absent path remains visible as such.
pub(crate) fn read_resolution_task_proof_at(
    repository: &Path,
    project: &ProjectDocument,
    commit: &str,
    ids: &BTreeSet<WorkId>,
    limit: usize,
) -> Result<BTreeMap<WorkId, Option<TaskDocument>>> {
    let mut proof = ids.iter().map(|&id| (id, None)).collect::<BTreeMap<_, _>>();
    if proof.is_empty() {
        return Ok(proof);
    }
    let reader = Reader::bounded(
        repository,
        &project.project_id,
        crate::operation_time::MINIMUM,
    )?;
    let tree = reader.commit_tree(commit, "resolution proof")?;
    let listed = automatic_task_entries(&reader, &tree, &mut proof, limit as u64)?;
    let wanted = listed
        .iter()
        .map(|(_, entry)| (entry.oid.as_str(), entry.name.as_str()))
        .collect::<Vec<_>>();
    let blobs = reader.blobs_with_limit(&wanted, limit, "engram sync --resolve-conflict")?;
    retain_automatic_tasks(
        project,
        &mut proof,
        listed
            .into_iter()
            .zip(blobs)
            .map(|((id, _), bytes)| (id, bytes)),
    );
    Ok(proof)
}

/// Read selected stages and automatic documents from one isolated merge-tree
/// result. Unmerged or invalid documents never witness an automatic choice.
pub(crate) fn read_resolution_merge_tasks(
    repository: &Path,
    project: &ProjectDocument,
    output: &[u8],
    stage_ids: &BTreeSet<WorkId>,
    automatic_ids: &BTreeSet<WorkId>,
) -> Result<ResolutionMergeTasks> {
    read_resolution_merge_tasks_with_budget(
        repository,
        project,
        output,
        stage_ids,
        automatic_ids,
        MAX_RESOLUTION_REPLAY_BYTES,
    )
}

pub(super) fn read_resolution_merge_tasks_with_budget(
    repository: &Path,
    project: &ProjectDocument,
    output: &[u8],
    stage_ids: &BTreeSet<WorkId>,
    automatic_ids: &BTreeSet<WorkId>,
    limit: usize,
) -> Result<ResolutionMergeTasks> {
    let mut parts = output.split(|byte| *byte == 0);
    let tree = super::super::ordinary::oid(parts.next().context("missing automatic merge tree")?)?;
    let mut automatic = automatic_ids
        .iter()
        .map(|&id| (id, None))
        .collect::<BTreeMap<_, _>>();
    let mut stages = Vec::new();
    for part in parts.take_while(|part| !part.is_empty()) {
        let (header, path) = std::str::from_utf8(part)?
            .split_once('\t')
            .context("invalid Git merge-tree conflict stage")?;
        if !path.starts_with(".engram/tasks/") {
            continue;
        }
        let id = task_path(path)?;
        automatic.remove(&id);
        if stage_ids.contains(&id) {
            let (index, oid) = task_conflict_stage(header)?;
            stages.push((id, index, oid, path));
        }
    }
    let reader = Reader::bounded(
        repository,
        &project.project_id,
        crate::operation_time::MINIMUM,
    )?;
    let mut wanted = stages
        .iter()
        .map(|&(_, _, oid, path)| (oid, path))
        .collect::<Vec<_>>();
    let stage_bytes = reader.check_sizes(
        &wanted,
        directory::MAX_FILE_BYTES,
        MAX_CONFLICT_STAGE_BYTES,
        super::super::QueryStderrPolicy::ErrorOnly,
        &|refusal| conflict_stage_refusal(&refusal),
    )?;
    let remaining = limit
        .checked_sub(stage_bytes)
        .context("Git task conflict stages exceed the replay byte limit")?;
    let listed = automatic_task_entries(&reader, &tree, &mut automatic, remaining as u64)?;
    wanted.extend(
        listed
            .iter()
            .map(|(_, entry)| (entry.oid.as_str(), entry.name.as_str())),
    );
    let mut blobs = reader
        .blobs_with_limit(&wanted, limit, "engram sync --resolve-conflict")?
        .into_iter();
    let stage_blobs = blobs.by_ref().take(stages.len());
    let stages = conflict_stage_rows(
        stages
            .into_iter()
            .zip(stage_blobs)
            .map(|((id, index, _, _), bytes)| (id, index, bytes)),
    )?;
    retain_automatic_tasks(
        project,
        &mut automatic,
        listed
            .into_iter()
            .zip(blobs)
            .map(|((id, _), bytes)| (id, bytes)),
    );
    Ok(ResolutionMergeTasks {
        stages,
        automatic,
        stage_bytes,
    })
}

fn automatic_task_entries(
    reader: &Reader<'_>,
    tree: &str,
    automatic: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    limit: u64,
) -> Result<Vec<(WorkId, super::Entry)>> {
    let mut listed = list_task_paths(reader, tree, automatic, true)?;
    retain_automatic_entries(&mut listed, automatic, limit);
    Ok(listed)
}

fn retain_automatic_entries(
    listed: &mut Vec<(WorkId, super::Entry)>,
    automatic: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    mut remaining: u64,
) {
    listed.retain(|(id, entry)| {
        // An opening can contain larger files than a publishable choice.
        // An unread original is neither usable proof nor a deletion.
        if let Some(left) = entry
            .size
            .filter(|&size| size <= directory::MAX_FILE_BYTES)
            .and_then(|size| remaining.checked_sub(size))
        {
            remaining = left;
            true
        } else {
            automatic.remove(id);
            false
        }
    });
}

fn retain_automatic_tasks(
    project: &ProjectDocument,
    automatic: &mut BTreeMap<WorkId, Option<TaskDocument>>,
    blobs: impl IntoIterator<Item = (WorkId, Vec<u8>)>,
) {
    for (id, bytes) in blobs {
        if let Some(doc) = resolution_proof_document(project, id, &bytes) {
            automatic.insert(id, Some(doc));
        } else {
            automatic.remove(&id);
        }
    }
}

fn resolution_proof_document(
    project: &ProjectDocument,
    id: WorkId,
    bytes: &[u8],
) -> Option<TaskDocument> {
    let doc = document(bytes, id).ok()?;
    task_sync::validate_selected_documents(project, [&doc]).ok()?;
    Some(doc)
}

/// Read selected task documents and their exact stored Git blob byte lengths
/// at `commit` in bounded path batches (`O(ids.len())`).
pub(crate) fn read_tasks_with_sizes_at(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    ids: impl IntoIterator<Item = WorkId>,
    deadline: Duration,
) -> Result<BTreeMap<WorkId, Option<(TaskDocument, u64)>>> {
    let mut selected = ids
        .into_iter()
        .map(|id| (id, None))
        .collect::<BTreeMap<_, _>>();
    if selected.is_empty() {
        return Ok(selected);
    }
    let reader = Reader::bounded(repository, project, deadline)?;
    let tree = reader.commit_tree(commit, "selected")?;
    read_task_paths(&reader, &tree, &mut selected)?;
    Ok(selected)
}

type TaskBlobs = BTreeMap<WorkId, Option<(TaskDocument, u64)>>;

/// Historical commits may lack snapshot admission. Only a valid
/// document in the named project can serve as evidence for a completion.
pub(crate) fn read_choice_tasks_at(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    ids: &BTreeSet<WorkId>,
) -> Result<BTreeMap<WorkId, TaskDocument>> {
    read_choice_tasks_at_bounded(
        repository,
        project,
        commit,
        ids,
        crate::operation_time::MINIMUM,
    )
}

/// Minimal completed-task acceptance summary retained from historical choice
/// verification so multi-chunk catch-ups discard raw blob bytes and full
/// `TaskDocument` bodies after each bounded `Reader::blobs` chunk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChoiceAcceptanceSummary {
    pub(crate) lifecycle: crate::WorkLifecycle,
    pub(crate) acceptance: Vec<String>,
    pub(crate) acceptance_bindings: Vec<crate::domain::AcceptanceBinding>,
}

#[cfg(test)]
thread_local! {
    static CHOICE_BATCH_CHUNK_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_DELTA_BYTES) };
}

fn choice_batch_chunk_limit() -> usize {
    #[cfg(test)]
    {
        CHOICE_BATCH_CHUNK_LIMIT.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        MAX_DELTA_BYTES
    }
}

#[cfg(test)]
pub(crate) fn with_choice_batch_chunk_limit<T>(limit: usize, run: impl FnOnce() -> T) -> T {
    struct Guard(usize);
    impl Drop for Guard {
        fn drop(&mut self) {
            CHOICE_BATCH_CHUNK_LIMIT.with(|cell| cell.set(self.0));
        }
    }
    let previous = CHOICE_BATCH_CHUNK_LIMIT.with(|cell| cell.replace(limit));
    let _guard = Guard(previous);
    run()
}

/// Batch-read historical choice acceptance summaries across many commits in
/// O(1) Git subprocesses (`cat-file --batch-check` + chunked `Reader::blobs`),
/// decoding project envelopes first, then consuming each bounded task blob
/// chunk and discarding raw bytes and full documents immediately after
/// extracting `ChoiceAcceptanceSummary`.
pub(crate) fn read_choice_acceptance_batch_until(
    repository: &Path,
    project: &ProjectId,
    requests: &BTreeMap<String, BTreeSet<WorkId>>,
    deadline: Instant,
) -> Result<BTreeMap<String, BTreeMap<WorkId, ChoiceAcceptanceSummary>>> {
    let commits: Vec<&str> = requests
        .iter()
        .filter(|(_, ids)| !ids.is_empty())
        .map(|(commit, _)| commit.as_str())
        .collect();
    if commits.is_empty() {
        return Ok(BTreeMap::new());
    }
    for &commit in &commits {
        task_sync::ledger::oid(commit)?;
    }

    enum Spec<'a> {
        Envelope(&'a str),
        Task(&'a str, WorkId),
    }

    let mut specs: Vec<(String, Spec<'_>)> = Vec::new();
    for &commit in &commits {
        specs.push((
            format!("{commit}:.engram/project.json"),
            Spec::Envelope(commit),
        ));
        for &id in &requests[commit] {
            specs.push((
                format!("{commit}:.engram/tasks/{}.json", id.0),
                Spec::Task(commit, id),
            ));
        }
    }

    let mut commit_env_oid: BTreeMap<&str, String> = BTreeMap::new();
    let mut env_sizes: BTreeMap<String, u64> = BTreeMap::new();
    let mut task_blob_oids: Vec<(&str, WorkId, String)> = Vec::new();
    let mut task_sizes: BTreeMap<String, u64> = BTreeMap::new();

    // Chunk `--batch-check` stdin well below `MAX_LISTING_BYTES` so large
    // multi-commit catch-ups never exceed stdin/stdout bounds.
    const CHECK_CHUNK_INPUT_BYTES: usize = 4 * 1024 * 1024;
    let mut start = 0;
    while start < specs.len() {
        let mut input = String::new();
        let mut end = start;
        while end < specs.len() {
            let line_len = specs[end].0.len() + 1;
            if end > start && input.len() + line_len > CHECK_CHUNK_INPUT_BYTES {
                break;
            }
            input.push_str(&specs[end].0);
            input.push('\n');
            end += 1;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "local Git query deadline exceeded");
        let meta_out = super::super::batch_path_metadata(
            repository,
            input.as_bytes(),
            remaining,
            super::super::MAX_LISTING_BYTES,
        )?;
        let meta_text = std::str::from_utf8(&meta_out)?;
        let mut lines = meta_text.lines();
        for (spec_str, kind) in &specs[start..end] {
            let line = lines
                .next()
                .context("truncated git cat-file --batch-check output")?;
            if let Some(missing_prefix) = line.strip_suffix(" missing")
                && missing_prefix == spec_str
            {
                // Unusable or missing historical envelope/task content omits
                // only that historical commit/task from the batch: marker reads
                // fail closed and intervening reads treat it as a candidate
                // mismatch whose relevance is decided by per-marker ancestry.
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(oid), Some(obj_type), Some(size_str), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(TaskSyncRefusal::InvalidGraph
                    .invalid("unexpected git cat-file --batch-check line")
                    .into());
            };
            task_sync::ledger::oid(oid)?;
            let size: u64 = size_str
                .parse()
                .context("invalid blob size from git cat-file --batch-check")?;
            if obj_type != "blob" || size > directory::MAX_FILE_BYTES {
                continue;
            }
            match *kind {
                Spec::Envelope(commit) => {
                    commit_env_oid.insert(commit, oid.to_owned());
                    env_sizes.entry(oid.to_owned()).or_insert(size);
                }
                Spec::Task(commit, id) => {
                    task_blob_oids.push((commit, id, oid.to_owned()));
                    task_sizes.entry(oid.to_owned()).or_insert(size);
                }
            }
        }
        anyhow::ensure!(
            lines.next().is_none(),
            "extra lines in git cat-file --batch-check output"
        );
        start = end;
    }

    let chunk_limit = choice_batch_chunk_limit();

    // Decode unique project envelopes first, discarding raw envelope bytes
    // after each chunk so only `notes_included: bool` is retained per envelope.
    let env_list: Vec<(&str, u64)> = env_sizes
        .iter()
        .map(|(oid, &size)| (oid.as_str(), size))
        .collect();
    let mut env_notes_included: BTreeMap<&str, bool> = BTreeMap::new();
    let mut e_start = 0;
    while e_start < env_list.len() {
        let mut e_end = e_start;
        let mut chunk_bytes = 0usize;
        while e_end < env_list.len() {
            let sz = usize::try_from(env_list[e_end].1).unwrap_or(usize::MAX);
            if e_end > e_start && chunk_bytes.saturating_add(sz) > chunk_limit {
                break;
            }
            chunk_bytes = chunk_bytes.saturating_add(sz);
            e_end += 1;
        }
        let wanted: Vec<(&str, &str)> = env_list[e_start..e_end]
            .iter()
            .map(|&(oid, _)| (oid, ".engram/project.json"))
            .collect();
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "local Git query deadline exceeded");
        let reader = Reader::bounded(repository, project, remaining)?;
        let bodies = reader.blobs(&wanted)?;
        for ((oid, _), bytes) in wanted.into_iter().zip(bodies) {
            // An invalid or mismatched historical envelope disqualifies only
            // commits carrying that envelope (treated as missing/mismatch by
            // callers); genuine Git I/O failures still propagate above.
            if let Ok(basis) = super::decode_folder_basis(&bytes, project) {
                env_notes_included.insert(oid, basis.profile.include_notes);
            }
        }
        e_start = e_end;
    }

    // Group task consumers by deduplicated blob OID so each unique task blob
    // is fetched, decoded, validated, and discarded within its own chunk,
    // retaining only `ChoiceAcceptanceSummary`.
    let mut blob_consumers: BTreeMap<&str, BTreeSet<(bool, WorkId)>> = BTreeMap::new();
    for &(commit, id, ref blob_oid) in &task_blob_oids {
        let Some(env_oid) = commit_env_oid.get(commit) else {
            continue;
        };
        let Some(&notes_included) = env_notes_included.get(env_oid.as_str()) else {
            continue;
        };
        blob_consumers
            .entry(blob_oid.as_str())
            .or_default()
            .insert((notes_included, id));
    }
    let task_list: Vec<(&str, u64)> = task_sizes
        .iter()
        .filter(|(oid, _)| blob_consumers.contains_key(oid.as_str()))
        .map(|(oid, &size)| (oid.as_str(), size))
        .collect();
    let mut summary_by_key: BTreeMap<(bool, &str, WorkId), ChoiceAcceptanceSummary> =
        BTreeMap::new();
    let mut t_start = 0;
    while t_start < task_list.len() {
        let mut t_end = t_start;
        let mut chunk_bytes = 0usize;
        while t_end < task_list.len() {
            let sz = usize::try_from(task_list[t_end].1).unwrap_or(usize::MAX);
            if t_end > t_start && chunk_bytes.saturating_add(sz) > chunk_limit {
                break;
            }
            chunk_bytes = chunk_bytes.saturating_add(sz);
            t_end += 1;
        }
        let wanted: Vec<(&str, &str)> = task_list[t_start..t_end]
            .iter()
            .map(|&(oid, _)| (oid, ".engram/tasks"))
            .collect();
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "local Git query deadline exceeded");
        let reader = Reader::bounded(repository, project, remaining)?;
        let bodies = reader.blobs(&wanted)?;
        for ((blob_oid, _), bytes) in wanted.into_iter().zip(bodies) {
            let Some(consumers) = blob_consumers.get(blob_oid) else {
                continue;
            };
            for &(notes_included, id) in consumers {
                let profile = task_sync::ProjectDocument {
                    format: task_sync::FORMAT.into(),
                    project_id: project.clone(),
                    notes_included,
                };
                // Invalid historical content disqualifies only this task as
                // evidence. Git, structure and size checks above still fail the read.
                if let Ok(doc) = document(&bytes, id)
                    && task_sync::validate_selected_documents(&profile, [&doc]).is_ok()
                {
                    summary_by_key.insert(
                        (notes_included, blob_oid, id),
                        ChoiceAcceptanceSummary {
                            lifecycle: doc.lifecycle,
                            acceptance: doc.acceptance,
                            acceptance_bindings: doc.acceptance_bindings,
                        },
                    );
                }
            }
        }
        t_start = t_end;
    }

    let mut out: BTreeMap<String, BTreeMap<WorkId, ChoiceAcceptanceSummary>> = BTreeMap::new();
    for &(commit, id, ref blob_oid) in &task_blob_oids {
        let Some(env_oid) = commit_env_oid.get(commit) else {
            continue;
        };
        let Some(&notes_included) = env_notes_included.get(env_oid.as_str()) else {
            continue;
        };
        if let Some(summary) = summary_by_key.get(&(notes_included, blob_oid.as_str(), id)) {
            out.entry(commit.to_owned())
                .or_default()
                .insert(id, summary.clone());
        }
    }
    Ok(out)
}

fn read_choice_tasks_at_bounded(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    ids: &BTreeSet<WorkId>,
    bound: Duration,
) -> Result<BTreeMap<WorkId, TaskDocument>> {
    let reader = Reader::bounded(repository, project, bound)?;
    let tree = reader.commit_tree(commit, "completion evidence")?;
    let (basis, _, _) = reader.metadata_with_size(&tree, project)?;
    let profile = task_sync::ProjectDocument {
        format: task_sync::FORMAT.into(),
        project_id: project.clone(),
        notes_included: basis.profile.include_notes,
    };
    let selected = ids.iter().map(|&id| (id, ())).collect();
    let listed = list_task_paths(&reader, &tree, &selected, false)?;
    Ok(task_blobs(&reader, listed)?
        .filter_map(|(id, bytes)| {
            // Invalid historical content disqualifies only this task as
            // evidence. Git, structure and size checks above still fail the read.
            let doc = document(&bytes, id).ok()?;
            task_sync::validate_selected_documents(&profile, [&doc]).ok()?;
            Some((id, doc))
        })
        .collect())
}

/// The requested committed documents and their immediate relation endpoints.
pub(crate) struct ImportTaskSelection {
    pub(crate) tasks: BTreeMap<WorkId, Option<TaskDocument>>,
    pub(crate) related: BTreeMap<WorkId, Option<TaskDocument>>,
}

pub(crate) fn read_import_task_selection(
    repository: &Path,
    project: &ProjectId,
    base: &str,
    commit: &str,
    ids: &[WorkId],
    recovery: &str,
    deadline: Duration,
) -> Result<ImportTaskSelection> {
    let reader = Reader::bounded(repository, project, deadline)?;
    let tree = reader.commit_tree(commit, "selected import")?;
    require_ancestor(&reader, base, commit, recovery)?;
    let mut selected = ids.iter().map(|id| (*id, None)).collect::<TaskBlobs>();
    read_task_paths(&reader, &tree, &mut selected)?;
    let mut related = selected
        .values()
        .flatten()
        .flat_map(|(task, _)| {
            task.parent_id
                .into_iter()
                .chain(task.prerequisites.iter().copied())
                .chain(task.superseded_by)
        })
        .filter(|id| !selected.contains_key(id))
        .map(|id| (id, None))
        .collect::<TaskBlobs>();
    if !related.is_empty() {
        read_task_paths(&reader, &tree, &mut related)?;
    }
    let documents = |blobs: TaskBlobs| {
        blobs
            .into_iter()
            .map(|(id, entry)| (id, entry.map(|(document, _)| document)))
            .collect()
    };
    Ok(ImportTaskSelection {
        tasks: documents(selected),
        related: documents(related),
    })
}

/// Sync must see pending removals before retrying them, even when the
/// comparison commit has not moved. List only the pending paths, without
/// opening their documents a second time.
pub(crate) fn absent_task_ids(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    ids: &[WorkId],
) -> Result<BTreeSet<WorkId>> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let reader = Reader::new(repository, project)?;
    let tree = reader.commit_tree(commit, "pending tasks")?;
    let mut missing = ids.iter().map(|&id| (id, ())).collect::<BTreeMap<_, _>>();
    for (id, _) in list_task_paths(&reader, &tree, &missing, false)? {
        missing.remove(&id);
    }
    Ok(missing.into_keys().collect())
}

fn list_task_paths<T>(
    reader: &Reader<'_>,
    tree: &str,
    selected: &BTreeMap<WorkId, T>,
    with_sizes: bool,
) -> Result<Vec<(WorkId, super::Entry)>> {
    let paths = selected
        .keys()
        .map(|id| format!(".engram/tasks/{}.json", id.0))
        .collect::<Vec<_>>();
    // Each listing stays well under the smallest platform command-line
    // limit, however many tasks are selected; the reader's one deadline
    // bounds them all.
    let mut listed = Vec::new();
    for batch in path_batches(&paths) {
        let mut args = vec!["ls-tree", "-z", "--full-name"];
        if with_sizes {
            args.push("--long");
        }
        args.extend([tree, "--"]);
        args.extend(batch.iter().map(String::as_str));
        for entry in super::parse_entries(&reader.query(&args)?)? {
            let id = task_path(&entry.name)?;
            if entry.mode != "100644" || entry.kind != "blob" {
                return Err(TaskSyncRefusal::DestinationNotFile
                    .invalid("task snapshot requires ordinary task blobs")
                    .into());
            }
            if !selected.contains_key(&id) {
                return Err(TaskSyncRefusal::InvalidGraph
                    .invalid("Git listed a task path that was not selected")
                    .into());
            }
            listed.push((id, entry));
        }
    }
    Ok(listed)
}

fn task_blobs(
    reader: &Reader<'_>,
    listed: Vec<(WorkId, super::Entry)>,
) -> Result<impl Iterator<Item = (WorkId, Vec<u8>)>> {
    let wanted = listed
        .iter()
        .map(|(_, entry)| (entry.oid.as_str(), entry.name.as_str()))
        .collect::<Vec<_>>();
    let blobs = reader.blobs(&wanted)?;
    Ok(listed.into_iter().map(|(id, _)| id).zip(blobs))
}

fn read_task_paths(reader: &Reader<'_>, tree: &str, selected: &mut TaskBlobs) -> Result<()> {
    let listed = list_task_paths(reader, tree, selected, false)?;
    for (id, bytes) in task_blobs(reader, listed)? {
        let size = u64::try_from(bytes.len())?;
        selected.insert(id, Some((document(&bytes, id)?, size)));
    }
    Ok(())
}

/// The argument bytes one listing may carry: a quarter of Windows' 32,767
/// character command line, leaving room for the hardening arguments.
const PATH_BATCH_BYTES: usize = 8 * 1024;

fn path_batches(paths: &[String]) -> Vec<&[String]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (index, path) in paths.iter().enumerate() {
        if index > start && bytes + path.len() + 1 > PATH_BATCH_BYTES {
            batches.push(&paths[start..index]);
            start = index;
            bytes = 0;
        }
        bytes += path.len() + 1;
    }
    if start < paths.len() {
        batches.push(&paths[start..]);
    }
    batches
}

fn require_ancestor(reader: &Reader<'_>, base: &str, incoming: &str, recovery: &str) -> Result<()> {
    if base == incoming {
        return Ok(());
    }
    let args = ["merge-base", "--is-ancestor", base, incoming];
    match reader.raw_query(&args) {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.downcast_ref::<super::super::QueryFailure>(),
                Some(super::super::QueryFailure::Nonzero { code: Some(1), .. })
            ) =>
        {
            // A shallow history can hide the path between the two commits, so
            // only a complete one proves they diverged. Nothing is fetched.
            if reader
                .query(&["rev-parse", "--is-shallow-repository"])?
                .trim_ascii()
                == b"true"
            {
                return Err(TaskSyncRefusal::SourceHistoryUnavailable
                    .invalid(format!(
                        "a shallow repository cannot prove {incoming} descends from the recorded source commit {base}; no object is fetched. Fetch the full history (`git fetch --unshallow`), or run `{recovery}` with your saved envelope"
                    ))
                    .into());
            }
            Err(TaskSyncRefusal::SourceHistoryDiverged
                .invalid(format!(
                    "the recorded source commit {base} is not an ancestor of {incoming}, as after a force-moved data branch; run `{recovery}` with your saved envelope"
                ))
                .into())
        }
        Err(error) => Err(query_error(&args, &error, None)),
    }
}

/// One task document from its blob bytes, which must name the same task as
/// its path; the batched read already bounded the bytes.
pub(super) fn document(bytes: &[u8], id: WorkId) -> Result<TaskDocument> {
    let task: TaskDocument =
        task_sync::parse(bytes).map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if task.id != id {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task filename/id mismatch")
            .into());
    }
    Ok(task)
}

#[cfg(test)]
pub(in crate::task_sync::git::delta) fn with_selection_group_limit<T>(
    limit: usize,
    run: impl FnOnce() -> T,
) -> T {
    struct Guard(usize);
    impl Drop for Guard {
        fn drop(&mut self) {
            SELECTION_GROUP_LIMIT.with(|cell| cell.set(self.0));
        }
    }
    let previous = SELECTION_GROUP_LIMIT.with(|cell| cell.replace(limit));
    let _guard = Guard(previous);
    run()
}

#[cfg(test)]
mod selection_limit_tests {
    use super::*;

    #[test]
    fn selection_limit_enforces_independent_group_bound() {
        let mut total = 0;
        check_selection_limit(&mut total, 64, 100, "compared parent task files", "rebuild")
            .unwrap();
        assert_eq!(total, 64);
        let error =
            check_selection_limit(&mut total, 37, 100, "compared parent task files", "rebuild")
                .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: TaskSyncRefusal::DestinationTreeLimit,
                ..
            })
        ));
    }

    #[test]
    fn terminal_conflict_always_emits_metadata_only_across_decision_legacy_and_nested_held_rows() {
        let sentinel = "SECRET_ESCAPED_DECISION_BODY";
        let malformed = format!(
            "{{\"title\":\"Peer edit\",\"\\u0064ecisions\":[{{\"body\":\"{sentinel}\"}}],}}"
        );
        let malformed_conflict = GitTaskConflict {
            task: WorkId::new(),
            reason: None,
            field: None,
            base: None,
            local: Some(malformed),
            incoming: Some("{\"title\":\"Local edit\"}".into()),
            held: None,
        };
        let encoded_malformed =
            serde_json::to_string(&malformed_conflict.for_terminal_json()).unwrap();
        assert!(!encoded_malformed.contains(sentinel), "{encoded_malformed}");
        assert!(
            !encoded_malformed.contains("Peer edit") && !encoded_malformed.contains("Local edit"),
            "malformed conflict must emit metadata only: {encoded_malformed}"
        );
        assert!(encoded_malformed.contains("\"operands_omitted\":\"metadata_only\""));

        let nested_held_conflict = GitTaskConflict {
            task: WorkId::new(),
            reason: None,
            field: None,
            base: Some("{\"title\":\"Outer base\"}".into()),
            local: Some(format!(
                "{{\"title\":\"Outer local\",\"decisions\":[{{\"body\":\"{sentinel}\"}}]}}"
            )),
            incoming: Some("{\"title\":\"Outer incoming\"}".into()),
            held: Some(Box::new(GitTaskConflict {
                task: WorkId::new(),
                reason: None,
                field: None,
                base: Some("{\"title\":\"Held base title\"}".into()),
                local: Some("{\"title\":\"Held local title\"}".into()),
                incoming: Some("{\"title\":\"Held incoming title\"}".into()),
                held: None,
            })),
        };
        let encoded_nested =
            serde_json::to_string(&nested_held_conflict.for_terminal_json()).unwrap();
        assert!(!encoded_nested.contains(sentinel), "{encoded_nested}");
        for prose in [
            "Outer base",
            "Outer local",
            "Outer incoming",
            "Held base title",
            "Held local title",
            "Held incoming title",
        ] {
            assert!(
                !encoded_nested.contains(prose),
                "nested held row must emit metadata only: {encoded_nested}"
            );
        }
        assert!(encoded_nested.contains("\"held\":{\"task\":"));
        assert!(encoded_nested.contains("\"operands_omitted\":\"metadata_only\""));

        // Legacy non-decision conflicts ALSO emit metadata only inline with zero content.
        let legacy_conflict = GitTaskConflict {
            task: WorkId::new(),
            reason: None,
            field: None,
            base: Some("{\"title\":\"Base legacy\"}".into()),
            local: Some("{\"title\":\"Local legacy edit\"}".into()),
            incoming: Some("{\"title\":\"Peer legacy edit\"}".into()),
            held: None,
        };
        let encoded_legacy = serde_json::to_string(&legacy_conflict.for_terminal_json()).unwrap();
        for prose in ["Base legacy", "Local legacy edit", "Peer legacy edit"] {
            assert!(
                !encoded_legacy.contains(prose),
                "legacy conflict must emit metadata only inline: {encoded_legacy}"
            );
        }
        assert!(encoded_legacy.contains(&legacy_conflict.task.0.to_string()));
        assert!(encoded_legacy.contains("\"operands_omitted\":\"metadata_only\""));
    }

    #[test]
    fn automatic_proof_budget_omits_rows_without_treating_them_as_deletions() {
        let [first, excess, last, absent] = std::array::from_fn(|_| WorkId::new());
        let mut automatic = [first, excess, last, absent]
            .into_iter()
            .map(|id| (id, None))
            .collect();
        let mut entries = [(first, 6), (excess, 5), (last, 4)]
            .into_iter()
            .map(|(id, size)| {
                (
                    id,
                    super::super::Entry {
                        mode: "100644".into(),
                        kind: "blob".into(),
                        oid: String::new(),
                        name: format!(".engram/tasks/{}.json", id.0),
                        size: Some(size),
                    },
                )
            })
            .collect();

        let replay_limit = 15;
        let stage_bytes = 5;
        retain_automatic_entries(&mut entries, &mut automatic, replay_limit - stage_bytes);

        assert_eq!(
            entries.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [first, last]
        );
        assert!(!automatic.contains_key(&excess));
        assert_eq!(automatic[&absent], None);
    }
}

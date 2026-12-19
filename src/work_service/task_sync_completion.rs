//! A resolved completion belongs to shared planning. The merge records which
//! task conflicts were decided. The two parent documents and the result carry
//! the actual choices, never a seal or a claim of execution on this host.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::task_sync_conflict::SyncConflictState;
use crate::{
    ProjectId, WorkId, WorkLifecycle,
    storage::CompletedTaskConflictKind,
    task_sync::{self, SharedCompletion, TaskDocument, git},
};

const SUBJECT: &str = "Merge shared project task data";
const MARKER: &str = "Engram-Completion-Choices-v1:";
// Unlike a Git content conflict, admission refuses one exact task after
// Git merges it cleanly. Never reinterpret an old choices list this way.
const REFUSAL: &str = "Engram-Completion-Refusal-v1:";
const FAST_FORWARD: &str = "Engram-Completion-Fast-Forward-v1:";
const ACCEPTANCE_MARKER: &str = "Engram-Acceptance-Choices-v1:";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChoiceKind {
    Content,
    Divergent,
    FastForward,
}

impl ChoiceKind {
    fn marker(self) -> &'static str {
        match self {
            Self::Content => MARKER,
            Self::Divergent => REFUSAL,
            Self::FastForward => FAST_FORWARD,
        }
    }

    fn from_bases(local: &str, bases: &[String]) -> Self {
        if bases.len() == 1 && bases[0] == local {
            Self::FastForward
        } else {
            Self::Divergent
        }
    }
}

/// Only these typed fields can reach stderr in private comparison mode.
#[derive(Clone, Debug, thiserror::Error)]
#[error(
    "Task {task} has an invalid completion choice. {reason}. conflict_id={conflict_id} {recovery}"
)]
pub(super) struct InvalidChoice {
    task: uuid::Uuid,
    reason: &'static str,
    conflict_id: String,
    recovery: String,
}

impl InvalidChoice {
    pub(super) fn retry(state: &SyncConflictState, id: WorkId, reason: &'static str) -> Self {
        Self {
            task: id.0,
            reason,
            conflict_id: state.conflict_id.clone(),
            recovery: format!("Retry with `{}`", state.resolve_command(false)),
        }
    }

    pub(super) fn history(state: &SyncConflictState, id: WorkId, reason: &'static str) -> Self {
        Self {
            task: id.0,
            reason,
            conflict_id: state.conflict_id.clone(),
            recovery: format!(
                "Keep your edits with `{}`, then rerun the original sync command with all its options on fresh inputs. If you used --comparison-dir, choose a fresh comparison directory",
                state.abort_command(false)
            ),
        }
    }
}

// Inspect only failed decodes. A decoder error can quote task text, so
// report only the failing field established by a typed read.
fn invalid_document(bytes: &[u8]) -> &'static str {
    let Ok(value) = crate::graph_snapshot::json_input::parse(bytes) else {
        return "Invalid task JSON";
    };
    let completion = &value["completion"];
    if WorkId::deserialize(&value["id"]).is_err() {
        "Invalid task UUID in id"
    } else if crate::WorkLifecycle::deserialize(&value["lifecycle"]).is_err() {
        "Invalid lifecycle. Use completed for a completion choice"
    } else if !completion.is_object() {
        "Expected a completion object"
    } else if chrono::DateTime::<chrono::Utc>::deserialize(&completion["completed_at"]).is_err() {
        "Invalid completion.completed_at timestamp"
    } else if task_sync::SharedActor::deserialize(&completion["actor"]).is_err() {
        "Invalid completion.actor"
    } else if !completion["summary"].is_string() {
        "Invalid completion.summary"
    } else if SharedCompletion::deserialize(completion).is_err() {
        "Invalid completion fields"
    } else {
        "Invalid task document"
    }
}

fn same_identity(a: &SharedCompletion, b: &SharedCompletion) -> bool {
    a.actor == b.actor && a.completed_at == b.completed_at
}

fn read(
    repo: &Path,
    project: &ProjectId,
    commit: &str,
    ids: &BTreeSet<WorkId>,
) -> Result<BTreeMap<WorkId, Option<TaskDocument>>> {
    git::read_tasks_at(
        repo,
        project,
        commit,
        ids.iter().copied(),
        crate::operation_time::MINIMUM,
    )
}

fn open(task: &TaskDocument) -> bool {
    task.lifecycle == crate::WorkLifecycle::Open && task.completion.is_none()
}

// An import can refuse a transition against local store state even when
// the two Git inputs do not themselves offer a pair to choose from.
pub(super) fn competing_completions((local, incoming): (&str, &str)) -> Result<bool> {
    let left: TaskDocument = serde_json::from_str(local)?;
    let right: TaskDocument = serde_json::from_str(incoming)?;
    Ok(left.lifecycle == crate::WorkLifecycle::Completed
        && right.lifecycle == crate::WorkLifecycle::Completed
        && left
            .completion
            .zip(right.completion)
            .is_some_and(|(a, b)| !same_identity(&a, &b)))
}

// Make a fresh clean-merge refusal require an edit. Both alternatives
// keep the other fields Git combined. The private comparison carries the
// original parent documents. Never regenerate a file on resume.
pub(super) fn mark_refused_file(
    bytes: &mut Vec<u8>,
    (local, incoming): (&str, &str),
) -> Result<()> {
    // The validation comparison already read these pinned documents.
    let (Some(left), Some(right)) = (
        serde_json::from_str::<TaskDocument>(local)?.completion,
        serde_json::from_str::<TaskDocument>(incoming)?.completion,
    ) else {
        return Ok(());
    };
    if same_identity(&left, &right) {
        return Ok(());
    }
    // Render shared fields once, with compact arrays. Pretty-printing a
    // large label list twice can exceed the opening limit even though
    // both parents and the merged task fit the committed file limit.
    let merged = crate::graph_snapshot::json_input::parse(bytes)?;
    let fields = merged.as_object().context("expected a merged task")?;
    let summary = merged["completion"]["summary"]
        .as_str()
        .context("missing merged completion summary")?;
    let mut marked = String::from("{\n");
    for (key, value) in fields {
        if key != "completion" {
            writeln!(marked, "  {}: {value},", serde_json::to_string(key)?)?;
        }
    }
    marked.push_str("  \"completion\": {\n");
    writeln!(
        marked,
        "    \"summary\": {},",
        serde_json::to_string(summary)?
    )?;
    for (marker, parent) in [("<<<<<<< local", left), ("=======", right)] {
        writeln!(marked, "{marker}")?;
        writeln!(
            marked,
            "    \"completed_at\": {},",
            serde_json::to_string(&parent.completed_at)?
        )?;
        writeln!(
            marked,
            "    \"actor\": {}",
            serde_json::to_string(&parent.actor)?
        )?;
    }
    marked.push_str(">>>>>>> incoming\n  }\n}\n");
    *bytes = marked.into_bytes();
    Ok(())
}

// A title conflict alone cannot turn an edit to an agreed completion into
// two independent completions. Require agreement across all real bases.
fn common_tasks(
    repo: &Path,
    project: &ProjectId,
    bases: &[String],
    ids: &BTreeSet<WorkId>,
) -> Result<BTreeMap<WorkId, TaskDocument>> {
    let (first, rest) = bases
        .split_first()
        .context("missing completion merge base")?;
    let mut agreed = git::read_choice_tasks_at(repo, project, first, ids)?;
    for base in rest {
        if agreed.is_empty() {
            break;
        }
        let tasks =
            git::read_choice_tasks_at(repo, project, base, &agreed.keys().copied().collect())?;
        agreed.retain(|id, task| {
            tasks.get(id).is_some_and(|other| {
                (open(task) && open(other))
                    || task
                        .completion
                        .as_ref()
                        .zip(other.completion.as_ref())
                        .is_some_and(|(a, b)| same_identity(a, b))
            })
        });
    }
    Ok(agreed)
}

#[derive(Clone, Copy)]
enum Resolution {
    Choose,
    ChooseRefused,
    Reopen,
    KeepLocal,
    KeepIncoming,
}

// On a completed base, a fresh choice needs an exact admission refusal.
// An earlier decision on the other branch takes precedence in either case.
async fn resolutions(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    local: &BTreeMap<WorkId, Option<TaskDocument>>,
    incoming: &BTreeMap<WorkId, Option<TaskDocument>>,
    refused_completions: &BTreeSet<WorkId>,
) -> Result<(BTreeMap<WorkId, Resolution>, ChoiceKind)> {
    let ids = local
        .iter()
        .filter_map(|(&id, entry)| {
            let task = entry.as_ref()?;
            let right = completion(incoming, id)?;
            ((super::task_sync_sync::is_git_conflict(state, id)
                || refused_completions.contains(&id))
                && (open(task)
                    || task
                        .completion
                        .as_ref()
                        .is_some_and(|left| !same_identity(left, right))))
            .then_some(id)
        })
        .collect::<BTreeSet<_>>();
    let mut decisions = BTreeMap::new();
    let default_kind = if state.fast_forward_refusal() {
        ChoiceKind::FastForward
    } else {
        ChoiceKind::Divergent
    };
    if ids.is_empty() {
        return Ok((decisions, default_kind));
    }
    let bases = super::task_sync_sync::completion_bases(common, state).await?;
    let a = &state.local_parent;
    let b = &state.incoming_parent;
    let admission_kind = ChoiceKind::from_bases(a, &bases);
    let mut from_local = BTreeMap::new();
    let mut from_incoming = BTreeMap::new();
    for (id, base) in common_tasks(repo, &state.project_id, &bases, &ids)? {
        let Some(right) = completion(incoming, id) else {
            continue;
        };
        let left = completion(local, id);
        if open(&base) && left.is_some() && super::task_sync_sync::is_git_conflict(state, id) {
            decisions.insert(id, Resolution::Choose);
        } else if let Some(previous) = base.completion {
            if let Some(left) = left {
                if same_identity(&previous, left) {
                    decisions.insert(
                        id,
                        if refused_completions.contains(&id) {
                            Resolution::ChooseRefused
                        } else {
                            Resolution::KeepLocal
                        },
                    );
                    from_incoming.insert(id, (left, right));
                } else if same_identity(&previous, right) {
                    decisions.insert(id, Resolution::KeepIncoming);
                    from_local.insert(id, (right, left));
                }
            } else if same_identity(&previous, right) {
                decisions.insert(id, Resolution::Reopen);
            }
        }
    }
    for (base, tip, pairs, winner) in [
        (a, b, from_incoming, Resolution::KeepIncoming),
        (b, a, from_local, Resolution::KeepLocal),
    ] {
        let prior = find_choices(repo, &state.project_id, &state.sync_ref, base, tip, pairs)?;
        for id in prior.into_keys() {
            decisions.insert(id, winner);
        }
    }
    // Keeping our own bytes leaves no identity delta for local import
    // to verify. Require the same proof the losing peer will need.
    let choose_refused: Vec<WorkId> = refused_completions
        .iter()
        .copied()
        .filter(|id| matches!(decisions.get(id), Some(Resolution::ChooseRefused)))
        .collect();
    if let Some(&id) = choose_refused.first() {
        let gap = || {
            InvalidChoice::history(
                state,
                id,
                if admission_kind == ChoiceKind::FastForward {
                    "Cannot reproduce the original fast-forward from the full history of both parents"
                } else {
                    "Cannot reproduce the original clean divergent merge from the full history of both parents"
                },
            )
        };
        let replay = super::task_sync_sync::replay_completion_merge(
            repo,
            &state.project_id,
            &state.sync_ref,
            a,
            b,
            admission_kind,
        )
        .await
        .with_context(gap)?
        .ok_or_else(gap)?;
        ensure!(
            replay.bases.len() == bases.len()
                && bases.iter().all(|base| replay.bases.contains(base))
                && choose_refused.iter().all(|cid| {
                    replay
                        .conflicts
                        .binary_search(&format!(".engram/tasks/{}.json", cid.0))
                        .is_err()
                }),
            gap()
        );
    }
    Ok((decisions, admission_kind))
}

#[allow(clippy::too_many_arguments)]
fn classify_clean_merged_completed_docs(
    repo: &Path,
    project: &ProjectId,
    sync_ref: &str,
    local_commit: &str,
    incoming_commit: &str,
    local_docs: &BTreeMap<WorkId, Option<TaskDocument>>,
    incoming_docs: &BTreeMap<WorkId, Option<TaskDocument>>,
    merged_docs: &BTreeMap<WorkId, TaskDocument>,
) -> Result<BTreeMap<WorkId, CompletedTaskConflictKind>> {
    let mut detected = BTreeMap::new();
    if merged_docs.is_empty() {
        return Ok(detected);
    }
    let mut from_incoming: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = BTreeMap::new();
    let mut from_local: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = BTreeMap::new();
    let mut comp_from_incoming: BTreeMap<WorkId, (&SharedCompletion, &SharedCompletion)> =
        BTreeMap::new();
    for (&id, merged) in merged_docs {
        let (Some(a), Some(b)) = (
            local_docs.get(&id).and_then(Option::as_ref),
            incoming_docs.get(&id).and_then(Option::as_ref),
        ) else {
            continue;
        };
        let (Some(ac), Some(bc), Some(mc)) = (
            a.completion.as_ref(),
            b.completion.as_ref(),
            merged.completion.as_ref(),
        ) else {
            continue;
        };
        if same_identity(ac, bc) {
            if a.acceptance != merged.acceptance
                || a.acceptance_bindings != merged.acceptance_bindings
            {
                from_incoming.insert(id, (a, merged));
            }
            if b.acceptance != merged.acceptance
                || b.acceptance_bindings != merged.acceptance_bindings
            {
                from_local.insert(id, (b, merged));
            }
        } else {
            // Differing completion identities across parents: classify strictly
            // against the actual local admission delta (`local -> merged`) so
            // a sanctioned local reopen/recompletion (where `merged` keeps
            // local's completion and acceptance) is never misattributed while
            // an unsupported incoming replacement (`ac -> mc`) and any
            // accompanying acceptance edit are both classified.
            if !same_identity(ac, mc) {
                comp_from_incoming.insert(id, (ac, mc));
            }
            if a.acceptance != merged.acceptance
                || a.acceptance_bindings != merged.acceptance_bindings
            {
                from_incoming.insert(id, (a, merged));
            }
        }
    }
    let verified_comp = if comp_from_incoming.is_empty() {
        BTreeMap::new()
    } else {
        find_choices(
            repo,
            project,
            sync_ref,
            local_commit,
            incoming_commit,
            comp_from_incoming.clone(),
        )?
    };
    let verifiable_in: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = from_incoming
        .iter()
        .filter(|&(id, &(_, merged))| {
            incoming_docs
                .get(id)
                .and_then(Option::as_ref)
                .is_some_and(|b| same_completed_acceptance(b, merged))
        })
        .map(|(&id, &pair)| (id, pair))
        .collect();
    let verifiable_out: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = from_local
        .iter()
        .filter(|&(id, &(_, merged))| {
            local_docs
                .get(id)
                .and_then(Option::as_ref)
                .is_some_and(|a| same_completed_acceptance(a, merged))
        })
        .map(|(&id, &pair)| (id, pair))
        .collect();
    let verified_in =
        verified_acceptance_pairs(repo, project, local_commit, incoming_commit, &verifiable_in)?;
    let verified_out = verified_acceptance_pairs(
        repo,
        project,
        incoming_commit,
        local_commit,
        &verifiable_out,
    )?;
    for (&id, merged) in merged_docs {
        let unverified_comp =
            comp_from_incoming.contains_key(&id) && !verified_comp.contains_key(&id);
        let unverified_in = from_incoming.contains_key(&id) && !verified_in.contains(&id);
        let unverified_out = from_local.contains_key(&id) && !verified_out.contains(&id);
        if !unverified_comp && !unverified_in && !unverified_out {
            continue;
        }
        let (Some(a), Some(b)) = (
            local_docs.get(&id).and_then(Option::as_ref),
            incoming_docs.get(&id).and_then(Option::as_ref),
        ) else {
            continue;
        };
        let acc_kind = if unverified_in || unverified_out {
            let (acc_diff, bind_diff) = if unverified_in {
                (
                    a.acceptance != merged.acceptance,
                    a.acceptance_bindings != merged.acceptance_bindings,
                )
            } else {
                (
                    a.acceptance != b.acceptance,
                    a.acceptance_bindings != b.acceptance_bindings,
                )
            };
            CompletedTaskConflictKind::from_completed_acceptance_diff(acc_diff, bind_diff)
        } else {
            None
        };
        let combined = match (unverified_comp, acc_kind) {
            (true, Some(acc)) => Some(acc.with_completion()),
            (true, None) => Some(CompletedTaskConflictKind::Completion),
            (false, Some(acc)) => Some(acc),
            (false, None) => None,
        };
        if let Some(kind) = combined {
            detected.insert(id, kind);
        }
    }
    Ok(detected)
}

fn is_same_completion_acceptance_diff(a: &TaskDocument, b: &TaskDocument) -> bool {
    a.lifecycle == WorkLifecycle::Completed
        && b.lifecycle == WorkLifecycle::Completed
        && a.completion
            .as_ref()
            .zip(b.completion.as_ref())
            .is_some_and(|(ac, bc)| same_identity(ac, bc))
        && (a.acceptance != b.acceptance || a.acceptance_bindings != b.acceptance_bindings)
}

fn is_completed_task_candidate_diff(a: &TaskDocument, b: &TaskDocument) -> bool {
    a.lifecycle == WorkLifecycle::Completed
        && b.lifecycle == WorkLifecycle::Completed
        && a.completion.is_some()
        && b.completion.is_some()
        && (a.acceptance != b.acceptance
            || a.acceptance_bindings != b.acceptance_bindings
            || a.completion
                .as_ref()
                .zip(b.completion.as_ref())
                .is_some_and(|(ac, bc)| !same_identity(ac, bc)))
}

/// Detect cleanly-merged completed-task completion or acceptance changes that
/// accompany a Git text conflict or mixed held editor on another path. For
/// same-identity parents, checks both directions (`local -> merged` and
/// `incoming -> merged`); for differing completion identities, classifies
/// strictly against the local admission delta (`local -> merged`) so
/// sanctioned local reopen/recompletion stays distinct from an unsupported
/// incoming replacement.
#[allow(clippy::too_many_arguments)]
pub(super) fn detect_clean_merged_acceptance_conflicts(
    repo: &Path,
    project: &ProjectId,
    sync_ref: &str,
    local_commit: &str,
    incoming_commit: &str,
    materialized_files: &BTreeMap<String, Vec<u8>>,
    excluded: &BTreeSet<WorkId>,
) -> Result<BTreeMap<WorkId, CompletedTaskConflictKind>> {
    if local_commit == incoming_commit {
        return Ok(BTreeMap::new());
    }
    let paths = super::task_sync_sync::changed_task_paths(repo, local_commit, incoming_commit)?;
    let ids: BTreeSet<WorkId> = paths
        .iter()
        .filter_map(|path| git::task_path(path).ok())
        .filter(|id| !excluded.contains(id))
        .collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    // Decode parent task documents per-task so a single invalid unrelated task
    // file does not abort opening the isolated conflict editor; final candidate
    // validation still validates every file before committing.
    let local_docs: BTreeMap<WorkId, Option<TaskDocument>> =
        git::read_choice_tasks_at(repo, project, local_commit, &ids)?
            .into_iter()
            .map(|(id, doc)| (id, Some(doc)))
            .collect();
    let incoming_docs: BTreeMap<WorkId, Option<TaskDocument>> =
        git::read_choice_tasks_at(repo, project, incoming_commit, &ids)?
            .into_iter()
            .map(|(id, doc)| (id, Some(doc)))
            .collect();
    let mut merged_docs: BTreeMap<WorkId, TaskDocument> = BTreeMap::new();
    for &id in &ids {
        let (Some(a), Some(b)) = (
            local_docs.get(&id).and_then(Option::as_ref),
            incoming_docs.get(&id).and_then(Option::as_ref),
        ) else {
            continue;
        };
        if !is_completed_task_candidate_diff(a, b) {
            continue;
        }
        let Some(bytes) = materialized_files.get(&format!("tasks/{}.json", id.0)) else {
            continue;
        };
        let Ok(merged) = task_sync::parse::<TaskDocument>(bytes) else {
            continue;
        };
        if merged.id == id && merged.lifecycle == WorkLifecycle::Completed {
            merged_docs.insert(id, merged);
        }
    }
    classify_clean_merged_completed_docs(
        repo,
        project,
        sync_ref,
        local_commit,
        incoming_commit,
        &local_docs,
        &incoming_docs,
        &merged_docs,
    )
}

/// Only unmerged task paths or the exact refused task qualify. Graph
/// validation can show unchanged neighbours.
pub(super) async fn message(
    repo: &Path,
    common: &Path,
    state: &SyncConflictState,
    tree: &str,
    files: &BTreeMap<String, Option<Vec<u8>>>,
) -> Result<String> {
    let mut message = SUBJECT.to_owned();
    // Use the opening's paths even if the editor removed a document.
    let ids = super::task_sync_sync::conflict_task_ids(repo, state)?;
    let refused_completions = state.refused_completions();
    let mut acceptance_candidates = BTreeSet::new();
    if let Some(refused) = state.refused_completed_acceptance() {
        acceptance_candidates.extend(
            refused
                .iter()
                .filter_map(|(&id, &kind)| kind.is_acceptance().then_some(id)),
        );
    }
    for &id in &ids {
        if super::task_sync_sync::is_git_conflict(state, id) {
            acceptance_candidates.insert(id);
        }
    }
    if ids.is_empty() && acceptance_candidates.is_empty() {
        return Ok(message);
    }
    let all_ids = ids
        .union(&acceptance_candidates)
        .copied()
        .collect::<BTreeSet<_>>();
    let incoming = read(repo, &state.project_id, &state.incoming_parent, &all_ids)?;
    let completed = ids
        .iter()
        .copied()
        .filter(|&id| completion(&incoming, id).is_some())
        .collect::<BTreeSet<_>>();
    let local_needed = completed
        .union(&acceptance_candidates)
        .copied()
        .collect::<BTreeSet<_>>();
    let local = read(repo, &state.project_id, &state.local_parent, &local_needed)?;
    let (decisions, admission_kind) =
        resolutions(repo, common, state, &local, &incoming, &refused_completions).await?;
    let mut content_completion_ids = Vec::new();
    let mut refused_completion_ids = Vec::new();
    for id in completed {
        let Some(right) = completion(&incoming, id) else {
            continue;
        };
        let refusal = |reason| InvalidChoice::retry(state, id, reason);
        if state.initial_task_changes.is_none()
            && completion(&local, id).is_some_and(|left| !same_identity(left, right))
        {
            return Err(InvalidChoice::history(
                state,
                id,
                "Saved comparison lacks the original conflict paths",
            )
            .into());
        }
        let unmerged = super::task_sync_sync::is_git_conflict(state, id);
        let Some(bytes) = files
            .get(&format!("tasks/{}.json", id.0))
            .and_then(Option::as_deref)
        else {
            // Choosing a real checkout deletion is a membership decision.
            // Leave it to the existing removal checks, including on legacy
            // openings that recheck every differing path.
            if matches!(local.get(&id), Some(None))
                && (unmerged
                    || (state.initial_task_changes.is_none() && state.opening.held.is_none()))
            {
                continue;
            }
            return Err(
                refusal("Missing task file. Restore it and select a parent's completion").into(),
            );
        };
        let task: TaskDocument =
            task_sync::parse(bytes).map_err(|_| refusal(invalid_document(bytes)))?;
        ensure!(
            task.id == id,
            refusal("Task UUID does not match its conflict path")
        );
        // Leave an exported reopen to normal writer admission. An Open
        // copy retained during a claim cannot authorize this transition.
        if open(&task) && matches!(decisions.get(&id), Some(Resolution::Reopen)) {
            continue;
        }
        let chosen = task.completion.as_ref().ok_or_else(|| {
            refusal("A conflict edit cannot reopen a completed task. Keep its completion")
        })?;
        ensure!(
            task.lifecycle == crate::WorkLifecycle::Completed,
            refusal("Completion and planning lifecycle disagree")
        );
        task_sync::validate_completion_summary(&chosen.summary).map_err(refusal)?;
        let Some(left) = completion(&local, id).filter(|left| {
            (unmerged || refused_completions.contains(&id)) && !same_identity(left, right)
        }) else {
            // A released SQLite edit may be shown beside a real conflict.
            // Never publish a replacement the peer could not verify.
            ensure!(
                same_identity(chosen, right),
                refusal(
                    "This comparison cannot record a choice. Keep the incoming completion identity"
                )
            );
            continue;
        };
        ensure!(
            same_identity(chosen, left) || same_identity(chosen, right),
            refusal("Choose one parent's actor and completion time together")
        );
        match decisions.get(&id) {
            Some(Resolution::Choose | Resolution::ChooseRefused) => {
                let profile = task_sync::ProjectDocument {
                    format: task_sync::FORMAT.into(),
                    project_id: state.project_id.clone(),
                    notes_included: state.include_notes,
                };
                for parent in [&local, &incoming] {
                    let doc = parent
                        .get(&id)
                        .and_then(Option::as_ref)
                        .context("missing completion parent")?;
                    task_sync::validate_selected_documents(&profile, [doc])
                        .map_err(|_| refusal("Invalid completed parent document"))?;
                }
            }
            Some(Resolution::KeepLocal) => {
                ensure!(
                    same_identity(chosen, left),
                    refusal("Keep the local completion identity when resolving this text conflict")
                );
                continue;
            }
            Some(Resolution::KeepIncoming) => {
                ensure!(
                    same_identity(chosen, right),
                    refusal(
                        "Keep the incoming completion identity when resolving this text conflict"
                    )
                );
                continue;
            }
            _ if refused_completions.contains(&id) => {
                return Err(refusal(
                    "The merge bases do not establish the local completion identity",
                )
                .into());
            }
            _ => {
                return Err(refusal(
                    "A completion choice requires a shared open task before both completions",
                )
                .into());
            }
        }
        if matches!(decisions.get(&id), Some(Resolution::ChooseRefused)) {
            refused_completion_ids.push(id);
        } else {
            content_completion_ids.push(id);
        }
    }
    for (marker, group) in [
        (MARKER, content_completion_ids),
        (admission_kind.marker(), refused_completion_ids),
    ] {
        if !group.is_empty() {
            let separator = if message == SUBJECT { "\n\n" } else { "\n" };
            write!(
                message,
                "{separator}{marker} {} {} {tree}",
                state.local_parent, state.incoming_parent
            )?;
            for id in group {
                write!(message, " {}", id.0)?;
            }
        }
    }
    let profile = task_sync::ProjectDocument {
        format: task_sync::FORMAT.into(),
        project_id: state.project_id.clone(),
        notes_included: state.include_notes,
    };
    let mut acceptance_ids = Vec::new();
    for id in acceptance_candidates {
        let (Some(left_doc), Some(right_doc)) = (
            local.get(&id).and_then(Option::as_ref),
            incoming.get(&id).and_then(Option::as_ref),
        ) else {
            continue;
        };
        if !acceptance_choice_eligible(left_doc, right_doc) {
            continue;
        }
        let refusal = |reason| InvalidChoice::retry(state, id, reason);
        let Some(bytes) = files
            .get(&format!("tasks/{}.json", id.0))
            .and_then(Option::as_deref)
        else {
            return Err(refusal(
                "Missing task file. Restore it and keep a completed task with valid acceptance criteria",
            )
            .into());
        };
        let task: TaskDocument =
            task_sync::parse(bytes).map_err(|_| refusal(invalid_document(bytes)))?;
        ensure!(
            task.id == id,
            refusal("Task UUID does not match its conflict path")
        );
        if open(&task)
            && (matches!(decisions.get(&id), Some(Resolution::Reopen)) || open(right_doc))
        {
            continue;
        }
        ensure!(
            task.lifecycle == WorkLifecycle::Completed && task.completion.is_some(),
            refusal(
                "A completed-task acceptance resolution cannot reopen the task; keep lifecycle completed and its completion"
            )
        );
        if let (Some(left_completion), None) =
            (left_doc.completion.as_ref(), right_doc.completion.as_ref())
        {
            ensure!(
                task.completion
                    .as_ref()
                    .is_some_and(|chosen| same_identity(chosen, left_completion)),
                refusal(
                    "Keep the local completion identity when resolving completed-task acceptance criteria"
                )
            );
        }
        task_sync::validate_selected_documents(&profile, [&task])
            .map_err(|_| refusal("Invalid resolved acceptance criteria or bindings"))?;
        acceptance_ids.push(id);
    }
    if !acceptance_ids.is_empty() {
        let separator = if message == SUBJECT { "\n\n" } else { "\n" };
        write!(
            message,
            "{separator}{ACCEPTANCE_MARKER} {} {} {tree}",
            state.local_parent, state.incoming_parent
        )?;
        for id in acceptance_ids {
            write!(message, " {}", id.0)?;
        }
    }
    Ok(message)
}

fn completion(
    tasks: &BTreeMap<WorkId, Option<TaskDocument>>,
    id: WorkId,
) -> Option<&SharedCompletion> {
    tasks.get(&id)?.as_ref()?.completion.as_ref()
}

/// A choice back to the local bytes has no local delta. Check what the
/// incoming peer would see on fast-forward for both completion identity and
/// completed-task acceptance/bindings. Only a verified choice can authorize a
/// reverse replacement.
pub(super) fn peer_refusal(
    repo: &Path,
    state: &SyncConflictState,
    candidate: &str,
) -> Result<Option<InvalidChoice>> {
    let selected_completions = state.refused_completions();
    let check_acceptance = state.local_parent != state.incoming_parent;
    if selected_completions.is_empty() && !check_acceptance {
        return Ok(None);
    }
    let base = &state.incoming_parent;
    let paths = super::task_sync_sync::changed_task_paths(repo, base, candidate)?;
    let ids = paths
        .iter()
        .map(|path| git::task_path(path))
        .collect::<Result<BTreeSet<_>>>()?;
    if ids.is_empty() {
        return Ok(None);
    }
    let after = read(repo, &state.project_id, candidate, &ids)?;
    let completed_after: BTreeSet<WorkId> = ids
        .iter()
        .copied()
        .filter(|id| {
            after.get(id).and_then(Option::as_ref).is_some_and(|doc| {
                doc.lifecycle == WorkLifecycle::Completed || doc.completion.is_some()
            })
        })
        .collect();
    if completed_after.is_empty() {
        return Ok(None);
    }
    // Incoming commits may carry a malformed task file that the conflict
    // editor repaired in `candidate`; decode `base` per-task so an invalid
    // peer document cannot block repairing it.
    let before: BTreeMap<WorkId, Option<TaskDocument>> =
        git::read_choice_tasks_at(repo, &state.project_id, base, &completed_after)?
            .into_iter()
            .map(|(id, doc)| (id, Some(doc)))
            .collect();
    if !selected_completions.is_empty() {
        let changed = completed_after
            .iter()
            .copied()
            .filter(|id| !selected_completions.contains(id))
            .filter_map(|id| {
                let old = completion(&before, id)?;
                let new = completion(&after, id)?;
                (!same_identity(old, new)).then_some((id, (old, new)))
            })
            .collect::<BTreeMap<_, _>>();
        if !changed.is_empty() {
            let accepted = find_choices(
                repo,
                &state.project_id,
                &state.sync_ref,
                base,
                candidate,
                changed.clone(),
            )?;
            if let Some(&id) = changed.keys().find(|id| !accepted.contains_key(id)) {
                return Ok(Some(InvalidChoice::retry(
                    state,
                    id,
                    "This task has no verified completion choice. Restore its incoming actor and completion time",
                )));
            }
        }
    }
    if check_acceptance {
        let acc_changed = completed_after
            .iter()
            .copied()
            .filter_map(|id| {
                let old = before.get(&id)?.as_ref()?;
                let new = after.get(&id)?.as_ref()?;
                is_same_completion_acceptance_diff(old, new).then_some((id, (old, new)))
            })
            .collect::<BTreeMap<_, _>>();
        if !acc_changed.is_empty() {
            let accepted =
                verified_acceptance_pairs(repo, &state.project_id, base, candidate, &acc_changed)?;
            if let Some(&id) = acc_changed.keys().find(|id| !accepted.contains(id)) {
                return Ok(Some(InvalidChoice::retry(
                    state,
                    id,
                    "This task has no verified acceptance choice. Restore its incoming acceptance criteria and bindings",
                )));
            }
        }
    }
    Ok(None)
}

/// Ordinary sync calls this only when a completed task's `acceptance` or
/// `acceptance_bindings` changes in the incoming delta. Verifies that a
/// resolution merge in `base..incoming` carrying an exact-parent/tree
/// `Engram-Acceptance-Choices-v1` marker settled the incoming acceptance
/// criteria and bindings and that no later commit on the ancestry path from
/// that merge to `incoming` altered them.
pub(super) fn verified_acceptance(
    repo: &Path,
    project: &ProjectId,
    delta: &git::VerifiedTaskDelta,
) -> Result<BTreeSet<WorkId>> {
    let changed = delta
        .changed
        .iter()
        .filter_map(|(&id, change)| {
            let old = change.before.as_ref()?;
            let new = change.after.as_ref()?;
            (old.lifecycle == WorkLifecycle::Completed
                && new.lifecycle == WorkLifecycle::Completed
                && (old.acceptance != new.acceptance
                    || old.acceptance_bindings != new.acceptance_bindings))
                .then_some((id, (old, new)))
        })
        .collect::<BTreeMap<_, _>>();
    verified_acceptance_pairs(
        repo,
        project,
        &delta.base_commit,
        &delta.incoming_commit,
        &changed,
    )
}

/// Re-verify held completed tasks released from `head.pending` whose incoming
/// document differs in `acceptance` or `acceptance_bindings` from SQLite after
/// `head.source` already advanced past the resolution commit.
pub(super) fn verified_held_acceptance(
    repo: &Path,
    project: &ProjectId,
    incoming_commit: &str,
    targets: &BTreeMap<WorkId, &TaskDocument>,
) -> Result<BTreeSet<WorkId>> {
    verified_acceptance_targets(repo, project, None, incoming_commit, targets)
}

fn acceptance_choice_eligible(left_doc: &TaskDocument, right_doc: &TaskDocument) -> bool {
    (left_doc.lifecycle == WorkLifecycle::Completed
        || right_doc.lifecycle == WorkLifecycle::Completed)
        && (left_doc.acceptance != right_doc.acceptance
            || left_doc.acceptance_bindings != right_doc.acceptance_bindings)
}

fn acceptance_choice_eligible_summaries(
    left: &git::ChoiceAcceptanceSummary,
    right: &git::ChoiceAcceptanceSummary,
) -> bool {
    (left.lifecycle == WorkLifecycle::Completed || right.lifecycle == WorkLifecycle::Completed)
        && (left.acceptance != right.acceptance
            || left.acceptance_bindings != right.acceptance_bindings)
}

fn same_completed_acceptance(a: &TaskDocument, b: &TaskDocument) -> bool {
    a.lifecycle == WorkLifecycle::Completed
        && b.lifecycle == WorkLifecycle::Completed
        && a.acceptance == b.acceptance
        && a.acceptance_bindings == b.acceptance_bindings
}

fn same_completed_acceptance_summary(a: &git::ChoiceAcceptanceSummary, b: &TaskDocument) -> bool {
    a.lifecycle == WorkLifecycle::Completed
        && b.lifecycle == WorkLifecycle::Completed
        && a.acceptance == b.acceptance
        && a.acceptance_bindings == b.acceptance_bindings
}

fn parse_acceptance_marker_record<'a>(
    record: &'a [u8],
    wanted: &BTreeSet<WorkId>,
) -> Result<Option<(&'a str, &'a str, &'a str, BTreeSet<WorkId>)>> {
    let Ok(rec) = std::str::from_utf8(record) else {
        return Ok(None);
    };
    let rec = rec.trim_start_matches('\n');
    let mut parts = rec.splitn(4, '\n');
    let Some(oid) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    task_sync::ledger::oid(oid)?;
    let Some(parents_line) = parts.next() else {
        return Ok(None);
    };
    let parents: Vec<&str> = parents_line.split_whitespace().collect();
    let [left, right] = parents.as_slice() else {
        return Ok(None);
    };
    task_sync::ledger::oid(left)?;
    task_sync::ledger::oid(right)?;
    let Some(tree) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    task_sync::ledger::oid(tree)?;
    let Some(body) = parts.next() else {
        return Ok(None);
    };
    let Some(trailers) = body.strip_prefix(&format!("{SUBJECT}\n\n")) else {
        return Ok(None);
    };
    let prefix = format!("{ACCEPTANCE_MARKER} {left} {right} {tree} ");
    let Some(list) = trailers.lines().find_map(|line| line.strip_prefix(&prefix)) else {
        return Ok(None);
    };
    let Ok(ids) = list
        .split_whitespace()
        .map(|s| uuid::Uuid::parse_str(s).map(WorkId))
        .collect::<Result<BTreeSet<_>, _>>()
    else {
        return Ok(None);
    };
    let ids: BTreeSet<WorkId> = ids.into_iter().filter(|id| wanted.contains(id)).collect();
    if ids.is_empty() {
        return Ok(None);
    }
    Ok(Some((oid, left, right, ids)))
}

/// Return the subset of `candidates` that are strict descendants of `marker`
/// using one full-history `git rev-list --ancestry-path --stdin` query under
/// the shared deadline.
fn marker_descendants_in_candidates(
    repo: &Path,
    marker: &str,
    candidates: &BTreeSet<&str>,
    deadline: std::time::Instant,
) -> Result<BTreeSet<String>> {
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut stdin = format!("^{marker}\n");
    for &c_oid in candidates {
        writeln!(stdin, "{c_oid}")?;
    }
    let keep: BTreeSet<String> = candidates.iter().map(|&c| c.to_owned()).collect();
    let found = git::stream_full_history_lines_until_with_input(
        repo,
        &["rev-list", "--ancestry-path", "--stdin"],
        stdin.as_bytes(),
        deadline,
        move |line| Ok(keep.contains(line).then(|| line.to_owned())),
    )
    .context(
        "verifying task-sync completed-task acceptance ancestry against full Git history (if this repository is shallow, run `git fetch --unshallow` and retry)",
    )?;
    Ok(found.into_iter().collect())
}

fn verified_acceptance_pairs(
    repo: &Path,
    project: &ProjectId,
    base: &str,
    tip: &str,
    changed: &BTreeMap<WorkId, (&TaskDocument, &TaskDocument)>,
) -> Result<BTreeSet<WorkId>> {
    let targets: BTreeMap<WorkId, &TaskDocument> = changed
        .iter()
        .map(|(&id, &(_, after))| (id, after))
        .collect();
    verified_acceptance_targets(repo, project, Some(base), tip, &targets)
}

fn verified_acceptance_targets(
    repo: &Path,
    project: &ProjectId,
    base: Option<&str>,
    tip: &str,
    targets: &BTreeMap<WorkId, &TaskDocument>,
) -> Result<BTreeSet<WorkId>> {
    let mut accepted = BTreeSet::new();
    if targets.is_empty() || base == Some(tip) {
        return Ok(accepted);
    }
    let bound = crate::operation_time::MINIMUM;
    let deadline = std::time::Instant::now() + bound;
    let rev_spec = match base {
        Some(b) => format!("{b}..{tip}"),
        None => tip.to_owned(),
    };
    // Stream marker discovery in a single full-history `git log` pass
    // (`GIT_SHALLOW_FILE=/dev/null`). When `base` is None and the held set fits
    // within a single argv batch (<= 128 IDs), filter by `--grep=<id>` so Git
    // skips unrelated historical resolutions before writing to stdout;
    // otherwise filter by `--grep={ACCEPTANCE_MARKER}` and discard unrelated
    // records while streaming so each matching marker is emitted at most once
    // regardless of how many task IDs are requested (including > 128).
    let target_ids: Vec<WorkId> = targets.keys().copied().collect();
    let mut wanted: BTreeSet<WorkId> = targets.keys().copied().collect();
    let grep_args: Vec<String> = if base.is_none() && target_ids.len() <= 128 {
        target_ids
            .iter()
            .map(|id| format!("--grep={}", id.0))
            .collect()
    } else {
        vec![format!("--grep={ACCEPTANCE_MARKER}")]
    };
    let mut args: Vec<&str> = Vec::with_capacity(grep_args.len() + 9);
    args.extend([
        "log",
        "--no-show-signature",
        "--topo-order",
        "--merges",
        "--fixed-strings",
        "-z",
        "--format=%H%n%P%n%T%n%B",
    ]);
    args.extend(grep_args.iter().map(String::as_str));
    args.push(&rev_spec);
    args.push("--");
    let wanted_for_stream = wanted.clone();
    let discovered =
        git::stream_full_history_records_until(repo, &args, None, deadline, move |record| {
            Ok(
                parse_acceptance_marker_record(record, &wanted_for_stream)?.map(
                    |(oid, left, right, ids)| {
                        (oid.to_owned(), left.to_owned(), right.to_owned(), ids)
                    },
                ),
            )
        })
        .context(
            "discovering task-sync completed-task acceptance choices against full Git history (if this repository is shallow, run `git fetch --unshallow` and retry)",
        )?;
    // Batch-read all discovered marker commits' result documents in one O(1)
    // multi-commit Git query, then batch-read only the parents of markers whose
    // result matched a target (reusing any parent commit already read as a
    // marker commit).
    let mut result_requests: BTreeMap<String, BTreeSet<WorkId>> = BTreeMap::new();
    for (oid, _, _, ids) in &discovered {
        result_requests
            .entry(oid.clone())
            .or_default()
            .extend(ids.iter().copied());
    }
    let result_docs =
        git::read_choice_acceptance_batch_until(repo, project, &result_requests, deadline)?;
    let mut matched_markers: Vec<(String, String, String, BTreeSet<WorkId>)> = Vec::new();
    let mut parent_requests: BTreeMap<String, BTreeSet<WorkId>> = BTreeMap::new();
    for (oid, left, right, ids) in discovered {
        let Some(result) = result_docs.get(&oid) else {
            continue;
        };
        let matched: BTreeSet<WorkId> = ids
            .into_iter()
            .filter(|id| {
                targets.get(id).is_some_and(|after| {
                    result
                        .get(id)
                        .is_some_and(|chosen| same_completed_acceptance_summary(chosen, after))
                })
            })
            .collect();
        if matched.is_empty() {
            continue;
        }
        for parent in [&left, &right] {
            for &id in &matched {
                if !result_docs
                    .get(parent)
                    .is_some_and(|docs| docs.contains_key(&id))
                {
                    parent_requests
                        .entry(parent.clone())
                        .or_default()
                        .insert(id);
                }
            }
        }
        matched_markers.push((oid, left, right, matched));
    }
    let parent_docs = if parent_requests.is_empty() {
        BTreeMap::new()
    } else {
        git::read_choice_acceptance_batch_until(repo, project, &parent_requests, deadline)?
    };
    let lookup_doc = |commit: &str, id: WorkId| -> Option<&git::ChoiceAcceptanceSummary> {
        result_docs
            .get(commit)
            .and_then(|docs| docs.get(&id))
            .or_else(|| parent_docs.get(commit).and_then(|docs| docs.get(&id)))
    };
    let mut marker_candidates: Vec<(String, BTreeSet<WorkId>)> = Vec::new();
    for (oid, left, right, matched) in matched_markers {
        if wanted.is_empty() {
            break;
        }
        let matched: BTreeSet<WorkId> = matched
            .into_iter()
            .filter(|&id| {
                wanted.contains(&id)
                    && lookup_doc(&left, id)
                        .zip(lookup_doc(&right, id))
                        .is_some_and(|(l, r)| acceptance_choice_eligible_summaries(l, r))
            })
            .collect();
        if matched.is_empty() {
            continue;
        }
        if oid == tip {
            for id in matched {
                wanted.remove(&id);
                accepted.insert(id);
            }
        } else {
            marker_candidates.push((oid, matched));
        }
    }
    if marker_candidates.is_empty() {
        return Ok(accepted);
    }
    let all_ids: BTreeSet<WorkId> = marker_candidates
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .filter(|id| !accepted.contains(id))
        .collect();
    if all_ids.is_empty() {
        return Ok(accepted);
    }
    // Run a single batched full-history `git log --topo-order --raw --stdin`
    // across all candidate tasks and markers so N separate resolution commits
    // never launch N overlapping history walks and shallow boundaries cannot
    // hide a superseding change.
    let log_range = match (base, marker_candidates.len()) {
        (Some(b), _) => format!("{b}..{tip}"),
        (None, 1) => format!("{}..{tip}", marker_candidates[0].0),
        (None, _) => {
            let mut common = Some(marker_candidates[0].0.clone());
            for chunk in marker_candidates[1..].chunks(64) {
                let Some(cur) = common.as_deref() else {
                    break;
                };
                let mut mb_args = vec!["merge-base", "--octopus", cur];
                for (m_oid, _) in chunk {
                    mb_args.push(m_oid.as_str());
                }
                match git::query_full_history_until(repo, &mb_args, deadline) {
                    Ok(out) => {
                        let next = std::str::from_utf8(&out)?.trim();
                        if next.is_empty() {
                            common = None;
                        } else {
                            task_sync::ledger::oid(next)?;
                            common = Some(next.to_owned());
                        }
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<git::QueryFailure>(),
                            Some(git::QueryFailure::Nonzero { code: Some(1), .. })
                        ) =>
                    {
                        common = None;
                    }
                    Err(error) => {
                        return Err(error.context(
                            "bounding task-sync completed-task acceptance history against full Git history (if this repository is shallow, run `git fetch --unshallow` and retry)",
                        ));
                    }
                }
            }
            match common {
                Some(base_oid) => format!("{base_oid}..{tip}"),
                None => tip.to_owned(),
            }
        }
    };
    let mut stdin = format!("{log_range}\n--\n");
    for id in &all_ids {
        writeln!(stdin, ".engram/tasks/{}.json", id.0)?;
    }
    let raw = git::query_listing_full_history_until_with_input(
        repo,
        &[
            "-c",
            "log.follow=false",
            "log",
            "--no-show-signature",
            "--topo-order",
            "--full-history",
            "--sparse",
            "--diff-merges=separate",
            "--no-renames",
            "--raw",
            "--format=COMMIT %H",
            "--stdin",
        ],
        stdin.as_bytes(),
        deadline,
        git::MAX_LISTING_BYTES,
    )
    .context(
        "checking task-sync completed-task acceptance supersession against full Git history (if this repository is shallow, run `git fetch --unshallow` and retry)",
    )?;
    let mut commit_pos: BTreeMap<&str, usize> = BTreeMap::new();
    let mut touched_by_id: BTreeMap<WorkId, BTreeSet<&str>> = BTreeMap::new();
    let mut current: Option<&str> = None;
    let mut next_pos = 0usize;
    for line in std::str::from_utf8(&raw)?.lines() {
        if let Some(oid) = line.strip_prefix("COMMIT ") {
            let oid = oid.trim();
            if !oid.is_empty() {
                task_sync::ledger::oid(oid)?;
                commit_pos.entry(oid).or_insert_with(|| {
                    let pos = next_pos;
                    next_pos += 1;
                    pos
                });
                current = Some(oid);
            }
        } else if line.starts_with(':')
            && let Some((_, path)) = line.split_once('\t')
            && let Some(oid) = current
            && oid != tip
            && let Ok(id) = git::task_path(path)
            && all_ids.contains(&id)
        {
            touched_by_id.entry(id).or_default().insert(oid);
        }
    }
    // Group only commits that appear before a task's marker in `--topo-order`
    // (the only commits that can possibly be descendants of that marker) and
    // batch-read all such commits in one O(1) multi-commit query.
    let mut to_read_by_commit: BTreeMap<&str, BTreeSet<WorkId>> = BTreeMap::new();
    for (marker_oid, ids) in &marker_candidates {
        let marker_pos = commit_pos.get(marker_oid.as_str()).copied();
        for &id in ids {
            if accepted.contains(&id) {
                continue;
            }
            if let Some(touched) = touched_by_id.get(&id) {
                for &c_oid in touched {
                    if c_oid != marker_oid.as_str()
                        && marker_pos.is_none_or(|m_pos| commit_pos[c_oid] < m_pos)
                    {
                        to_read_by_commit.entry(c_oid).or_default().insert(id);
                    }
                }
            }
        }
    }
    let mut intervening_requests: BTreeMap<String, BTreeSet<WorkId>> = BTreeMap::new();
    for (&c_oid, c_ids) in &to_read_by_commit {
        for &id in c_ids {
            if lookup_doc(c_oid, id).is_none() {
                intervening_requests
                    .entry(c_oid.to_owned())
                    .or_default()
                    .insert(id);
            }
        }
    }
    let intervening_docs = if intervening_requests.is_empty() {
        BTreeMap::new()
    } else {
        git::read_choice_acceptance_batch_until(repo, project, &intervening_requests, deadline)?
    };
    let mut mismatched_by_id: BTreeMap<WorkId, BTreeSet<&str>> = BTreeMap::new();
    for (c_oid, c_ids) in to_read_by_commit {
        for id in c_ids {
            let doc = lookup_doc(c_oid, id)
                .or_else(|| intervening_docs.get(c_oid).and_then(|docs| docs.get(&id)));
            let matches = targets.get(&id).is_some_and(|expected| {
                doc.is_some_and(|d| same_completed_acceptance_summary(d, expected))
            });
            if !matches {
                mismatched_by_id.entry(id).or_default().insert(c_oid);
            }
        }
    }
    // For each marker with candidate mismatching commits, run one full-history
    // `git rev-list --ancestry-path --stdin` query over that marker's
    // candidate set, preserving exact task-to-commit association.
    for (marker_oid, ids) in &marker_candidates {
        let marker_pos = commit_pos.get(marker_oid.as_str()).copied();
        let mut marker_candidates_set: BTreeSet<&str> = BTreeSet::new();
        for &id in ids {
            if accepted.contains(&id) {
                continue;
            }
            if let Some(mismatched) = mismatched_by_id.get(&id) {
                for &c_oid in mismatched {
                    if c_oid != marker_oid.as_str()
                        && marker_pos.is_none_or(|m_pos| commit_pos[c_oid] < m_pos)
                    {
                        marker_candidates_set.insert(c_oid);
                    }
                }
            }
        }
        let descendants = if marker_candidates_set.is_empty() {
            BTreeSet::new()
        } else {
            marker_descendants_in_candidates(
                repo,
                marker_oid.as_str(),
                &marker_candidates_set,
                deadline,
            )?
        };
        for &id in ids {
            if accepted.contains(&id) {
                continue;
            }
            let superseded = !descendants.is_empty()
                && mismatched_by_id.get(&id).is_some_and(|mismatched| {
                    mismatched.iter().any(|&c_oid| {
                        c_oid != marker_oid.as_str()
                            && marker_pos.is_none_or(|m_pos| commit_pos[c_oid] < m_pos)
                            && descendants.contains(c_oid)
                    })
                });
            if !superseded {
                accepted.insert(id);
            }
        }
    }
    Ok(accepted)
}

/// Ordinary sync calls this only for changes between two completed identities.
/// Search just the new history: the resolution can precede a later export.
/// A fresh ordinary merge, or a copied message on different inputs, cannot
/// turn an arbitrary changed task into an explicit decision.
pub(super) fn verified(
    repo: &Path,
    project: &ProjectId,
    sync_ref: &str,
    delta: &git::VerifiedTaskDelta,
) -> Result<BTreeMap<WorkId, SharedCompletion>> {
    let changed = delta
        .changed
        .iter()
        .filter_map(|(&id, change)| {
            let old = change.before.as_ref()?.completion.as_ref()?;
            let new = change.after.as_ref()?.completion.as_ref()?;
            (!same_identity(old, new)).then_some((id, (old, new)))
        })
        .collect::<BTreeMap<_, _>>();
    find_choices(
        repo,
        project,
        sync_ref,
        &delta.base_commit,
        &delta.incoming_commit,
        changed,
    )
}

fn find_choices(
    repo: &Path,
    project: &ProjectId,
    sync_ref: &str,
    base: &str,
    tip: &str,
    mut changed: BTreeMap<WorkId, (&SharedCompletion, &SharedCompletion)>,
) -> Result<BTreeMap<WorkId, SharedCompletion>> {
    let mut accepted = BTreeMap::new();
    if changed.is_empty() {
        return Ok(accepted);
    }
    let bound = crate::operation_time::MINIMUM;
    // An unrelated receiver export can be the first parent of a clean
    // merge. The decision on the incoming side is then newly reachable
    // but does not descend from that export.
    let range = format!("{base}..{tip}");
    let merges = git::query(
        repo,
        &[
            "rev-list",
            "--topo-order",
            "--merges",
            "--fixed-strings",
            &format!("--grep={MARKER}"),
            &format!("--grep={REFUSAL}"),
            &format!("--grep={FAST_FORWARD}"),
            &range,
            "--",
        ],
        false,
        None,
        bound,
    )?;
    for oid in std::str::from_utf8(&merges)?.lines() {
        task_sync::ledger::oid(oid)?;
        let bytes = git::query(repo, &["cat-file", "commit", oid], false, None, bound)?;
        let commit = git::observe_commit(oid, &bytes)?;
        let [left, right] = commit.parents.as_slice() else {
            continue;
        };
        let Some(body) = bytes
            .windows(2)
            .position(|p| p == b"\n\n")
            .and_then(|pos| std::str::from_utf8(&bytes[pos + 2..]).ok())
        else {
            continue;
        };
        let Some(trailers) = body.strip_prefix(&format!("{SUBJECT}\n\n")) else {
            continue;
        };
        let matched_trailers: Vec<(ChoiceKind, &str)> = [
            ChoiceKind::Content,
            ChoiceKind::Divergent,
            ChoiceKind::FastForward,
        ]
        .into_iter()
        .filter_map(|kind| {
            let marker = kind.marker();
            let prefix = format!("{marker} {left} {right} {} ", commit.tree);
            trailers
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .map(|list| (kind, list))
        })
        .collect();
        if matched_trailers.is_empty() {
            continue;
        }
        for (kind, list) in matched_trailers {
            let refused = kind != ChoiceKind::Content;
            let Ok(ids) = list
                .split_whitespace()
                .map(|s| uuid::Uuid::parse_str(s).map(WorkId))
                .collect::<Result<BTreeSet<_>, _>>()
            else {
                continue;
            };
            let ids = ids
                .into_iter()
                .filter(|id| changed.contains_key(id))
                .collect::<BTreeSet<_>>();
            if ids.is_empty() {
                continue;
            }
            let a = git::read_choice_tasks_at(repo, project, left, &ids)?;
            let b = git::read_choice_tasks_at(repo, project, right, &ids)?;
            let result = git::read_choice_tasks_at(repo, project, oid, &ids)?;
            let mut candidates = Vec::new();
            for id in ids {
                // A later resolution can choose the same winner against a
                // different parent. Keep looking for this receiver's pair.
                let &(old, new) = changed.get(&id).context("missing completion delta")?;
                let (Some(x), Some(y), Some(chosen)) = (
                    a.get(&id).and_then(|doc| doc.completion.as_ref()),
                    b.get(&id).and_then(|doc| doc.completion.as_ref()),
                    result.get(&id).and_then(|doc| doc.completion.as_ref()),
                ) else {
                    continue;
                };
                if same_identity(chosen, new)
                    && ((same_identity(old, x) && same_identity(new, y))
                        || (same_identity(old, y) && same_identity(new, x)))
                {
                    candidates.push((id, old));
                }
            }
            if candidates.is_empty() {
                continue;
            }
            // Reproduce Git's unmerged paths once for this parent pair. Content
            // markers require the task itself to be an unmerged Git conflict;
            // admission markers require the task itself to merge cleanly and
            // match the agreed completed identity on the first parent.
            let Some(replay) = super::task_sync_sync::completion_conflicts(
                repo, project, sync_ref, left, right, kind,
            )?
            else {
                continue;
            };
            let eligible = candidates
                .iter()
                .filter_map(|&(id, _)| {
                    let path = format!(".engram/tasks/{}.json", id.0);
                    let in_conflicts = replay.conflicts.binary_search(&path).is_ok();
                    let matches_mode = if refused { !in_conflicts } else { in_conflicts };
                    matches_mode.then_some(id)
                })
                .collect::<BTreeSet<_>>();
            if eligible.is_empty() {
                continue;
            }
            let agreed = common_tasks(repo, project, &replay.bases, &eligible)?;
            for (id, old) in candidates {
                let eligible = agreed.get(&id).is_some_and(|base| {
                    if refused {
                        base.completion
                            .as_ref()
                            .zip(a.get(&id).and_then(|doc| doc.completion.as_ref()))
                            .is_some_and(|(prior, local)| same_identity(prior, local))
                    } else {
                        open(base)
                    }
                });
                if eligible {
                    accepted.insert(id, old.clone());
                    changed.remove(&id);
                }
            }
            if changed.is_empty() {
                break;
            }
        }
        if changed.is_empty() {
            break;
        }
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path, process::Command};

    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::{
        ChildRequirement, ProjectId, WorkId, WorkItemKind, WorkLifecycle,
        task_sync::{ProjectDocument, SharedActor, SharedCompletion, TaskDocument},
    };

    fn git_ok(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_DEFAULT_REF_FORMAT", "files")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.join("absent-global-config"))
            .args(args)
            .output()
            .expect("git invocation");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    fn completed_doc(id: WorkId, title: &str, criteria: &[&str]) -> TaskDocument {
        TaskDocument {
            id,
            external_ref: None,
            title: title.to_owned(),
            outcome: "Outcome".to_owned(),
            acceptance: criteria.iter().map(|s| (*s).to_owned()).collect(),
            acceptance_bindings: Vec::new(),
            evaluation_mode: None,
            kind: WorkItemKind::Task,
            priority: 1,
            labels: Vec::new(),
            assigned_to: None,
            deferred_until: None,
            lifecycle: WorkLifecycle::Completed,
            parent_id: None,
            child_requirement: ChildRequirement::Required,
            prerequisites: Vec::new(),
            blockers: Vec::new(),
            superseded_by: None,
            disposal_reason: None,
            completion: Some(SharedCompletion {
                completed_at: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
                actor: SharedActor {
                    actor_id: "alice".to_owned(),
                    actor_kind: "agent".to_owned(),
                },
                summary: "done".to_owned(),
            }),
            notes: Vec::new(),
            decisions: Vec::new(),
            activity: BTreeMap::new(),
        }
    }

    fn write_engram_tree(repo: &Path, project: &ProjectId, docs: &[&TaskDocument]) -> String {
        let engram_dir = repo.join(".engram");
        let tasks_dir = engram_dir.join("tasks");
        std::fs::create_dir_all(&tasks_dir).unwrap();
        let proj = ProjectDocument {
            format: task_sync::FORMAT.into(),
            project_id: project.clone(),
            notes_included: false,
        };
        let profile = task_sync::progress::ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        for doc in docs {
            let bytes = serde_json::to_vec_pretty(doc).unwrap();
            std::fs::write(tasks_dir.join(format!("{}.json", doc.id.0)), &bytes).unwrap();
        }
        let basis = task_sync::directory::IncrementalBasis {
            format: task_sync::directory::INCREMENTAL_FORMAT.to_owned(),
            inventory_root: task_sync::inventory::InventoryRoot::ZERO,
            task_count: docs.len() as u64,
            cut: task_sync::progress::ExportCut {
                position: 0,
                anchor: None,
            },
        };
        let envelope =
            task_sync::directory::incremental_envelope(&proj, &profile, basis, false).unwrap();
        std::fs::write(engram_dir.join("project.json"), envelope).unwrap();
        git_ok(repo, &["add", ".engram"]);
        git_ok(repo, &["write-tree"])
    }

    fn commit_docs(
        repo: &Path,
        project: &ProjectId,
        parents: &[&str],
        docs: &[&TaskDocument],
        message: &str,
    ) -> String {
        let tree = write_engram_tree(repo, project, docs);
        let mut args = vec!["commit-tree", &tree];
        for p in parents {
            args.push("-p");
            args.push(p);
        }
        args.push("-m");
        args.push(message);
        git_ok(repo, &args)
    }

    fn resolution_commit(
        repo: &Path,
        project: &ProjectId,
        left: &str,
        right: &str,
        docs: &[&TaskDocument],
        marked_ids: &[WorkId],
    ) -> String {
        let tree = write_engram_tree(repo, project, docs);
        let id_list = marked_ids
            .iter()
            .map(|id| id.0.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let msg = format!("{SUBJECT}\n\n{ACCEPTANCE_MARKER} {left} {right} {tree} {id_list}");
        git_ok(
            repo,
            &["commit-tree", &tree, "-p", left, "-p", right, "-m", &msg],
        )
    }

    #[test]
    fn verified_acceptance_pairs_covers_resolve_catchup_carry_and_rejects_unmarked_or_superseded() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_ok(repo, &["init", "-q"]);
        git_ok(repo, &["config", "user.name", "Test"]);
        git_ok(repo, &["config", "user.email", "test@example.com"]);
        let project = ProjectId("test/engram".to_owned());
        let id = WorkId(uuid::Uuid::now_v7());

        let doc_a = completed_doc(id, "Task", &["Criteria A"]);
        let doc_b = completed_doc(id, "Task", &["Criteria B"]);
        let doc_b_title = completed_doc(id, "Task updated title", &["Criteria B"]);
        let doc_c = completed_doc(id, "Task updated title", &["Criteria C"]);
        let doc_a_local_title = completed_doc(id, "Task local title", &["Criteria A"]);
        let doc_b_merged_title = completed_doc(id, "Task local title", &["Criteria B"]);

        let base = commit_docs(repo, &project, &[], &[&doc_a], "base A");
        let unmarked_b = commit_docs(repo, &project, &[&base], &[&doc_b], "unmarked B");

        // 1. Unmarked edit is refused immediately.
        let mut changed = BTreeMap::from([(id, (&doc_a, &doc_b))]);
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &unmarked_b, &changed)
                .unwrap()
                .is_empty()
        );

        // 2. Direct resolution M1(B) is accepted.
        let m1 = resolution_commit(repo, &project, &base, &unmarked_b, &[&doc_b], &[id]);
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &m1, &changed)
                .unwrap()
                .contains(&id)
        );

        // 3. Title edit on top of M1(B) and clean divergent merge with local title edit preserve B.
        let after_title = commit_docs(repo, &project, &[&m1], &[&doc_b_title], "title edit");
        changed.insert(id, (&doc_a, &doc_b_title));
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &after_title, &changed)
                .unwrap()
                .contains(&id)
        );
        let local_title = commit_docs(
            repo,
            &project,
            &[&base],
            &[&doc_a_local_title],
            "local title edit",
        );
        let divergent_carry = commit_docs(
            repo,
            &project,
            &[&local_title, &after_title],
            &[&doc_b_merged_title],
            "clean divergent carry",
        );
        changed.insert(id, (&doc_a_local_title, &doc_b_merged_title));
        assert!(
            verified_acceptance_pairs(repo, &project, &local_title, &divergent_carry, &changed)
                .unwrap()
                .contains(&id)
        );

        // 4. Multi-step offline catch-up A -> M1(B) -> M2(C) is accepted.
        let unmarked_c = commit_docs(repo, &project, &[&after_title], &[&doc_c], "unmarked C");
        let m2 = resolution_commit(repo, &project, &after_title, &unmarked_c, &[&doc_c], &[id]);
        changed.insert(id, (&doc_a, &doc_c));
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &m2, &changed)
                .unwrap()
                .contains(&id)
        );

        // 5. Unmarked revert M1(B) -> R(A) -> U(B) (both linear and merge
        // revert) is rejected as superseded even under log.diffMerges=combined.
        git_ok(repo, &["config", "log.diffMerges", "combined"]);
        let revert_a = commit_docs(repo, &project, &[&m1], &[&doc_a], "unmarked revert A");
        let reapply_b = commit_docs(
            repo,
            &project,
            &[&revert_a],
            &[&doc_b],
            "unmarked reapply B",
        );
        changed.insert(id, (&doc_a, &doc_b));
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &reapply_b, &changed)
                .unwrap()
                .is_empty()
        );
        let merge_revert_a = commit_docs(
            repo,
            &project,
            &[&m1, &base],
            &[&doc_a],
            "unmarked merge revert A",
        );
        let reapply_after_merge_revert = commit_docs(
            repo,
            &project,
            &[&merge_revert_a],
            &[&doc_b],
            "unmarked reapply B after merge revert",
        );
        assert!(
            verified_acceptance_pairs(
                repo,
                &project,
                &base,
                &reapply_after_merge_revert,
                &changed,
            )
            .unwrap()
            .is_empty(),
            "superseded choice must be rejected across a merge revert even under log.diffMerges=combined"
        );

        // 6. Forged trailer (copied parents/tree from M1 onto a different commit) is rejected.
        let forged_msg = format!(
            "{SUBJECT}\n\n{ACCEPTANCE_MARKER} {base} {unmarked_b} 0000000000000000000000000000000000000000 {}",
            id.0
        );
        let forged = commit_docs(
            repo,
            &project,
            &[&base, &unmarked_b],
            &[&doc_b],
            &forged_msg,
        );
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &forged, &changed)
                .unwrap()
                .is_empty()
        );

        // 7. A merge whose two parents agree on completed pair A cannot
        // manufacture authority to change it to B even with exact parents/tree
        // in the trailer.
        let mut doc_a_title = doc_a.clone();
        doc_a_title.title = "Task A renamed".to_owned();
        let peer_same_a = commit_docs(
            repo,
            &project,
            &[&base],
            &[&doc_a_title],
            "peer keeps completed acceptance A",
        );
        let forged_same_parents =
            resolution_commit(repo, &project, &base, &peer_same_a, &[&doc_b], &[id]);
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &forged_same_parents, &changed)
                .unwrap()
                .is_empty(),
            "merge whose parents agree on completed acceptance must not authorize a new pair"
        );

        // 8. Shallow-boundary supersession bypass: even when `.git/shallow`
        // hides the ancestry between `m1` and `revert_a` while `m1` remains
        // reachable through the other parent of a merge, full-history
        // verification must still see `revert_a` as a descendant of `m1` and
        // reject the unmarked return to B; missing parent objects fail closed.
        let merge_with_shallow_revert = commit_docs(
            repo,
            &project,
            &[&m1, &reapply_b],
            &[&doc_b],
            "merge carrying m1 alongside shallow-hidden revert->reapply",
        );
        let shallow_file = repo.join(".git").join("shallow");
        std::fs::write(&shallow_file, format!("{revert_a}\n")).unwrap();
        assert!(
            verified_acceptance_pairs(repo, &project, &base, &merge_with_shallow_revert, &changed,)
                .unwrap()
                .is_empty(),
            "shallow boundary must not hide supersession when full history is present"
        );
        std::fs::remove_file(&shallow_file).unwrap();

        // Missing parent object behind a shallow boundary must fail closed.
        let truncated_dir = tempfile::tempdir().unwrap();
        let truncated = truncated_dir.path();
        git_ok(truncated, &["init", "-q"]);
        let t_base = commit_docs(truncated, &project, &[], &[&doc_a], "t base");
        let t_u = commit_docs(truncated, &project, &[&t_base], &[&doc_b], "t u");
        let t_m1 = resolution_commit(truncated, &project, &t_base, &t_u, &[&doc_b], &[id]);
        let t_rev = commit_docs(truncated, &project, &[&t_m1], &[&doc_a], "t rev");
        let t_reapply = commit_docs(truncated, &project, &[&t_rev], &[&doc_b], "t reapply");
        let t_merge = commit_docs(
            truncated,
            &project,
            &[&t_m1, &t_reapply],
            &[&doc_b],
            "t merge",
        );
        std::fs::write(truncated.join(".git").join("shallow"), format!("{t_rev}\n")).unwrap();
        let missing_obj = truncated
            .join(".git")
            .join("objects")
            .join(&t_base[..2])
            .join(&t_base[2..]);
        std::fs::remove_file(&missing_obj).unwrap();
        assert!(
            verified_acceptance_pairs(truncated, &project, &t_base, &t_merge, &changed).is_err(),
            "missing historical commit objects behind a shallow boundary must fail closed"
        );

        // 9. Opening a Git text conflict with an unrelated malformed task JSON
        // on one parent must keep decode failures local to that task and still
        // classify valid completed tasks.
        let valid_id = WorkId(uuid::Uuid::now_v7());
        let bad_id = WorkId(uuid::Uuid::now_v7());
        let v_a = completed_doc(valid_id, "Valid", &["V1"]);
        let v_b = completed_doc(valid_id, "Valid", &["V2"]);
        let bad_local = completed_doc(bad_id, "Bad", &["B1"]);
        let c_local = commit_docs(repo, &project, &[], &[&v_a, &bad_local], "c local");
        let _ = write_engram_tree(repo, &project, &[&v_b, &bad_local]);
        std::fs::write(
            repo.join(".engram")
                .join("tasks")
                .join(format!("{}.json", bad_id.0)),
            b"{not valid json",
        )
        .unwrap();
        git_ok(repo, &["add", ".engram"]);
        let bad_tree = git_ok(repo, &["write-tree"]);
        let c_incoming = git_ok(
            repo,
            &["commit-tree", &bad_tree, "-p", &c_local, "-m", "bad task"],
        );
        let materialized = BTreeMap::from([
            (
                format!("tasks/{}.json", valid_id.0),
                serde_json::to_vec_pretty(&v_b).unwrap(),
            ),
            (
                format!("tasks/{}.json", bad_id.0),
                b"{not valid json".to_vec(),
            ),
        ]);
        let detected = detect_clean_merged_acceptance_conflicts(
            repo,
            &project,
            "refs/engram/data/engram-data",
            &c_local,
            &c_incoming,
            &materialized,
            &BTreeSet::new(),
        )
        .expect("malformed unrelated task must not abort opening classification");
        assert_eq!(
            detected.get(&valid_id),
            Some(&CompletedTaskConflictKind::Acceptance)
        );
        assert!(!detected.contains_key(&bad_id));
    }

    #[test]
    fn verified_acceptance_pairs_requires_whole_pair_and_batches_multi_task_catchup() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_ok(repo, &["init", "-q"]);
        git_ok(repo, &["config", "user.name", "Test"]);
        git_ok(repo, &["config", "user.email", "test@example.com"]);
        let project = ProjectId("test/engram".to_owned());

        // 1. Whole-pair verification: two independent resolutions on the same
        // completed task (one editing criteria, another adding a binding)
        // produce a combined (criteria, bindings) pair that neither marker
        // resolved. It must be refused from base AND from both branch parents
        // until one resolution settles the combined pair, after which all
        // baselines admit it.
        let id = WorkId(uuid::Uuid::now_v7());
        let base_doc = completed_doc(id, "Split task", &["Criterion 1", "Criterion 2"]);
        let mut crit1_doc = base_doc.clone();
        crit1_doc.acceptance = vec!["Criterion 1 edited".to_owned(), "Criterion 2".to_owned()];
        let mut bind1_doc = base_doc.clone();
        bind1_doc.acceptance_bindings = vec![crate::domain::AcceptanceBinding {
            criterion: 1,
            requirement: serde_json::from_value(serde_json::json!({ "check_kind": "test" }))
                .unwrap(),
        }];
        let mut merged_combined = crit1_doc.clone();
        merged_combined.acceptance_bindings = bind1_doc.acceptance_bindings.clone();

        let base = commit_docs(repo, &project, &[], &[&base_doc], "base");
        let u_crit1 = commit_docs(repo, &project, &[&base], &[&crit1_doc], "unmarked crit1");
        let m_crit1 = resolution_commit(repo, &project, &base, &u_crit1, &[&crit1_doc], &[id]);
        let u_bind1 = commit_docs(repo, &project, &[&base], &[&bind1_doc], "unmarked bind1");
        let m_bind1 = resolution_commit(repo, &project, &base, &u_bind1, &[&bind1_doc], &[id]);
        let unmarked_combined = commit_docs(
            repo,
            &project,
            &[&m_crit1, &m_bind1],
            &[&merged_combined],
            "unmarked clean merge combining criteria + binding",
        );
        for (label, from_commit, from_doc) in [
            ("base", base.as_str(), &base_doc),
            ("criteria-parent", m_crit1.as_str(), &crit1_doc),
            ("binding-parent", m_bind1.as_str(), &bind1_doc),
        ] {
            let changed = BTreeMap::from([(id, (from_doc, &merged_combined))]);
            assert!(
                verified_acceptance_pairs(
                    repo,
                    &project,
                    from_commit,
                    &unmarked_combined,
                    &changed,
                )
                .unwrap()
                .is_empty(),
                "{label}: combined (criteria, bindings) pair new to both parents must be refused"
            );
        }
        let resolved_combined = resolution_commit(
            repo,
            &project,
            &m_bind1,
            &m_crit1,
            &[&merged_combined],
            &[id],
        );
        for (label, from_commit, from_doc) in [
            ("base", base.as_str(), &base_doc),
            ("criteria-parent", m_crit1.as_str(), &crit1_doc),
            ("binding-parent", m_bind1.as_str(), &bind1_doc),
        ] {
            let changed = BTreeMap::from([(id, (from_doc, &merged_combined))]);
            assert!(
                verified_acceptance_pairs(
                    repo,
                    &project,
                    from_commit,
                    &resolved_combined,
                    &changed,
                )
                .unwrap()
                .contains(&id),
                "{label}: settled combined pair must be admitted without another resolve"
            );
        }

        // 3. Multi-task catch-up batching: 140 tasks (> 128-ID chunk boundary)
        // settled in one resolution commit followed by an unrelated commit must
        // run exactly 2 batched git logs (1 streaming discovery + 1
        // supersession), never repeating discovery per 128 tasks.
        let mut batch_ids = Vec::new();
        let mut before_docs = Vec::new();
        let mut after_docs = Vec::new();
        for i in 0..140 {
            let wid = WorkId(uuid::Uuid::now_v7());
            batch_ids.push(wid);
            before_docs.push(completed_doc(wid, &format!("Task {i}"), &["Old"]));
            after_docs.push(completed_doc(wid, &format!("Task {i}"), &["New"]));
        }
        let unrelated_id = WorkId(uuid::Uuid::now_v7());
        let unrelated_before = completed_doc(unrelated_id, "Unrelated", &["Stay"]);
        let unrelated_after = completed_doc(unrelated_id, "Unrelated renamed", &["Stay"]);

        let mut refs_before: Vec<&TaskDocument> = before_docs.iter().collect();
        refs_before.push(&unrelated_before);
        let mut refs_after: Vec<&TaskDocument> = after_docs.iter().collect();
        refs_after.push(&unrelated_before);
        let mut refs_followup: Vec<&TaskDocument> = after_docs.iter().collect();
        refs_followup.push(&unrelated_after);

        let batch_base = commit_docs(repo, &project, &[], &refs_before, "batch base");
        let batch_unmarked = commit_docs(repo, &project, &[&batch_base], &refs_after, "batch peer");
        let batch_resolved = resolution_commit(
            repo,
            &project,
            &batch_base,
            &batch_unmarked,
            &refs_after,
            &batch_ids,
        );
        let batch_tip = commit_docs(
            repo,
            &project,
            &[&batch_resolved],
            &refs_followup,
            "unrelated follow-up title edit",
        );
        let batch_changed: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = batch_ids
            .iter()
            .enumerate()
            .map(|(i, &wid)| (wid, (&before_docs[i], &after_docs[i])))
            .collect();

        let log_launches = Arc::new(AtomicUsize::new(0));
        let log_launches_hook = Arc::clone(&log_launches);
        let prev = crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(Some(Box::new(move |cmd| {
                if cmd == "log" {
                    log_launches_hook.fetch_add(1, Ordering::Relaxed);
                }
            })))
        });
        let verified =
            verified_acceptance_pairs(repo, &project, &batch_base, &batch_tip, &batch_changed);
        crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(prev);
        });
        let verified = verified.unwrap();
        assert_eq!(verified.len(), batch_ids.len());
        assert_eq!(
            log_launches.load(Ordering::Relaxed),
            2,
            "140-task resolution catch-up (> 128 boundary) must run exactly 2 batched git logs (discovery + supersession)"
        );

        // 4. Separate-marker catch-up: 12 independent tasks settled in 12
        // successive resolution commits (each untouched afterward) must also
        // run exactly 1 batched git log across the range, never 12 nested walks.
        let mut sep_ids = Vec::new();
        let mut sep_before = Vec::new();
        let mut sep_after = Vec::new();
        for i in 0..12 {
            let wid = WorkId(uuid::Uuid::now_v7());
            sep_ids.push(wid);
            sep_before.push(completed_doc(wid, &format!("Sep {i}"), &["Old"]));
            sep_after.push(completed_doc(wid, &format!("Sep {i}"), &["New"]));
        }
        let mut current_docs = sep_before.clone();
        let sep_base = commit_docs(
            repo,
            &project,
            &[],
            &current_docs.iter().collect::<Vec<_>>(),
            "sep base",
        );
        let mut tip = sep_base.clone();
        for i in 0..sep_ids.len() {
            current_docs[i] = sep_after[i].clone();
            let doc_refs: Vec<&TaskDocument> = current_docs.iter().collect();
            let unmarked = commit_docs(repo, &project, &[&tip], &doc_refs, &format!("u-{i}"));
            tip = resolution_commit(repo, &project, &tip, &unmarked, &doc_refs, &[sep_ids[i]]);
        }
        let sep_changed: BTreeMap<WorkId, (&TaskDocument, &TaskDocument)> = sep_ids
            .iter()
            .enumerate()
            .map(|(i, &wid)| (wid, (&sep_before[i], &sep_after[i])))
            .collect();
        let sep_logs = Arc::new(AtomicUsize::new(0));
        let sep_logs_hook = Arc::clone(&sep_logs);
        let sep_obj_queries = Arc::new(AtomicUsize::new(0));
        let sep_obj_queries_hook = Arc::clone(&sep_obj_queries);
        let prev = crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(Some(Box::new(move |cmd| {
                if cmd == "log" {
                    sep_logs_hook.fetch_add(1, Ordering::Relaxed);
                } else if matches!(cmd, "cat-file" | "ls-tree") {
                    sep_obj_queries_hook.fetch_add(1, Ordering::Relaxed);
                }
            })))
        });
        let sep_verified = verified_acceptance_pairs(repo, &project, &sep_base, &tip, &sep_changed);
        crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(prev);
        });
        assert_eq!(sep_verified.unwrap().len(), sep_ids.len());
        assert_eq!(
            sep_logs.load(Ordering::Relaxed),
            2,
            "12 separate resolution commits must still launch exactly 2 batched git logs (discovery + supersession)"
        );
        assert!(
            sep_obj_queries.load(Ordering::Relaxed) <= 10,
            "12 separate resolution commits must batch historical object reads in O(1) Git queries (got {} object queries, not per-marker fan-out)",
            sep_obj_queries.load(Ordering::Relaxed)
        );

        // 5. Held-task release (`base = None`): settled pair admitted after
        // `head.source` advances past the marker without inspecting unrelated
        // resolution commits; unmarked/superseded refused.
        let held_targets: BTreeMap<WorkId, &TaskDocument> =
            BTreeMap::from([(sep_ids[0], &sep_after[0])]);
        let held_logs = Arc::new(AtomicUsize::new(0));
        let held_logs_hook = Arc::clone(&held_logs);
        let held_obj_queries = Arc::new(AtomicUsize::new(0));
        let held_obj_queries_hook = Arc::clone(&held_obj_queries);
        let prev = crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(Some(Box::new(move |cmd| {
                if cmd == "log" {
                    held_logs_hook.fetch_add(1, Ordering::Relaxed);
                } else if matches!(cmd, "cat-file" | "ls-tree") {
                    held_obj_queries_hook.fetch_add(1, Ordering::Relaxed);
                }
            })))
        });
        let held_ok = verified_held_acceptance(repo, &project, &tip, &held_targets);
        crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(prev);
        });
        assert!(
            held_ok.unwrap().contains(&sep_ids[0]),
            "settled held completed task must verify when released after source advanced"
        );
        assert_eq!(
            held_logs.load(Ordering::Relaxed),
            2,
            "held-task verification must run O(1) batched git logs"
        );
        assert!(
            held_obj_queries.load(Ordering::Relaxed) <= 10,
            "held-task verification must batch historical object reads in O(1) Git queries (got {})",
            held_obj_queries.load(Ordering::Relaxed)
        );

        // 5b. Multi-chunk task blob decoding: force a tiny chunk limit so the
        // 12 separate-marker task blobs span multiple `Reader::blobs` chunks,
        // confirming envelopes decode first and each task chunk is decoded and
        // discarded cleanly into `ChoiceAcceptanceSummary`.
        let multi_chunk_cat_files = Arc::new(AtomicUsize::new(0));
        let multi_chunk_hook = Arc::clone(&multi_chunk_cat_files);
        let prev = crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(Some(Box::new(move |cmd| {
                if cmd == "cat-file" {
                    multi_chunk_hook.fetch_add(1, Ordering::Relaxed);
                }
            })))
        });
        let chunked_verified = crate::task_sync::git::with_choice_batch_chunk_limit(1024, || {
            verified_acceptance_pairs(repo, &project, &sep_base, &tip, &sep_changed)
        });
        crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(prev);
        });
        assert_eq!(chunked_verified.unwrap().len(), sep_ids.len());
        assert!(
            multi_chunk_cat_files.load(Ordering::Relaxed) > sep_obj_queries.load(Ordering::Relaxed),
            "small chunk limit must span multiple task blob chunks while producing identical verification"
        );

        // 5c. Mismatching sibling history: 20 sequential mismatching edits on
        // an independent branch merged with a settled marker must launch 0
        // `merge-base` processes and 1 batched `rev-list --ancestry-path`
        // query for the marker (instead of 20 per-pair `merge-base` launches).
        let sib_id = WorkId(uuid::Uuid::now_v7());
        let sib_a = completed_doc(sib_id, "Sib", &["A"]);
        let sib_b = completed_doc(sib_id, "Sib", &["B"]);
        let sib_base = commit_docs(repo, &project, &[], &[&sib_a], "sib base");
        let sib_u = commit_docs(repo, &project, &[&sib_base], &[&sib_b], "sib u");
        let sib_m = resolution_commit(repo, &project, &sib_base, &sib_u, &[&sib_b], &[sib_id]);
        let mut sib_side = sib_base.clone();
        for i in 0..20 {
            let mut d = sib_a.clone();
            d.title = format!("Sibling edit {i}");
            sib_side = commit_docs(repo, &project, &[&sib_side], &[&d], &format!("sib {i}"));
        }
        // Put `sib_m` first and `sib_side` second so `--topo-order` emits all
        // 20 mismatching sibling commits before `sib_m`, exercising the
        // batched ancestry query rather than the topo-order prefilter.
        let sib_merge = commit_docs(
            repo,
            &project,
            &[&sib_m, &sib_side],
            &[&sib_b],
            "merge settled marker with sibling edits",
        );
        let sib_changed = BTreeMap::from([(sib_id, (&sib_a, &sib_b))]);
        let sib_merge_bases = Arc::new(AtomicUsize::new(0));
        let sib_mb_hook = Arc::clone(&sib_merge_bases);
        let sib_rev_lists = Arc::new(AtomicUsize::new(0));
        let sib_rl_hook = Arc::clone(&sib_rev_lists);
        let prev = crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(Some(Box::new(move |cmd| {
                if cmd == "merge-base" {
                    sib_mb_hook.fetch_add(1, Ordering::Relaxed);
                } else if cmd == "rev-list" {
                    sib_rl_hook.fetch_add(1, Ordering::Relaxed);
                }
            })))
        });
        let sib_res =
            verified_acceptance_pairs(repo, &project, &sib_base, &sib_merge, &sib_changed);
        crate::task_sync::git::BEFORE_QUERY.with(|cell| {
            cell.replace(prev);
        });
        assert!(
            sib_res.unwrap().contains(&sib_id),
            "settled marker must survive unrelated sibling mismatching history"
        );
        assert_eq!(
            sib_merge_bases.load(Ordering::Relaxed),
            0,
            "supersession must not launch per-pair merge-base processes"
        );
        assert_eq!(
            sib_rev_lists.load(Ordering::Relaxed),
            1,
            "20 mismatching sibling commits for one marker must use 1 rev-list --ancestry-path query"
        );

        // 5d. Repaired sibling branch with a missing/invalid project envelope
        // before a valid tip must not block catch-up of a settled marker, while
        // an invalid-envelope commit descending from the marker still supersedes
        // it; `log.showSignature=true` must not break machine-readable walks.
        git_ok(repo, &["config", "log.showSignature", "true"]);
        let _ = write_engram_tree(repo, &project, &[&sib_a]);
        std::fs::remove_file(repo.join(".engram").join("project.json")).unwrap();
        git_ok(repo, &["add", "-A", ".engram"]);
        let broken_env_tree = git_ok(repo, &["write-tree"]);
        let broken_sibling = git_ok(
            repo,
            &[
                "commit-tree",
                &broken_env_tree,
                "-p",
                &sib_side,
                "-m",
                "broken sibling missing project.json",
            ],
        );
        let mut sib_repaired_doc = sib_a.clone();
        sib_repaired_doc.title = "Repaired sibling".to_owned();
        let repaired_sibling = commit_docs(
            repo,
            &project,
            &[&broken_sibling],
            &[&sib_repaired_doc],
            "repaired sibling tip",
        );
        let merge_with_broken_sibling = commit_docs(
            repo,
            &project,
            &[&sib_m, &repaired_sibling],
            &[&sib_b],
            "merge settled marker with repaired sibling",
        );
        assert!(
            verified_acceptance_pairs(
                repo,
                &project,
                &sib_base,
                &merge_with_broken_sibling,
                &sib_changed,
            )
            .unwrap()
            .contains(&sib_id),
            "repaired sibling commit with missing envelope outside marker ancestry must not block catch-up"
        );
        let broken_descendant = git_ok(
            repo,
            &[
                "commit-tree",
                &broken_env_tree,
                "-p",
                &sib_m,
                "-m",
                "broken descendant missing project.json",
            ],
        );
        let reapplied_after_broken = commit_docs(
            repo,
            &project,
            &[&broken_descendant],
            &[&sib_b],
            "reapply B after broken descendant",
        );
        assert!(
            verified_acceptance_pairs(
                repo,
                &project,
                &sib_base,
                &reapplied_after_broken,
                &sib_changed,
            )
            .unwrap()
            .is_empty(),
            "missing-envelope commit descending from marker must still supersede and fail closed"
        );
        git_ok(repo, &["config", "--unset", "log.showSignature"]);
        let mut reverted_sep = current_docs.clone();
        reverted_sep[0] = sep_before[0].clone();
        let rev_c = commit_docs(
            repo,
            &project,
            &[&tip],
            &reverted_sep.iter().collect::<Vec<_>>(),
            "revert sep 0",
        );
        let reapplied_c = commit_docs(
            repo,
            &project,
            &[&rev_c],
            &current_docs.iter().collect::<Vec<_>>(),
            "unmarked reapply sep 0",
        );
        assert!(
            verified_held_acceptance(repo, &project, &reapplied_c, &held_targets)
                .unwrap()
                .is_empty(),
            "superseded held completed task must be refused"
        );

        // 6. Opening classifier (`classify_clean_merged_completed_docs`) must
        // flag a task whose parent tips both superseded an earlier (B, binding)
        // choice even when Git merges the tips back into (B, binding).
        let sup_id = WorkId(uuid::Uuid::now_v7());
        let doc_a0 = completed_doc(sup_id, "Sup", &["A"]);
        let mut doc_b_bind = completed_doc(sup_id, "Sup", &["B"]);
        doc_b_bind.acceptance_bindings = vec![crate::domain::AcceptanceBinding {
            criterion: 1,
            requirement: serde_json::from_value(serde_json::json!({ "check_kind": "test" }))
                .unwrap(),
        }];
        let doc_b0 = completed_doc(sup_id, "Sup", &["B"]);
        let mut doc_a_bind = doc_a0.clone();
        doc_a_bind.acceptance_bindings = doc_b_bind.acceptance_bindings.clone();

        let sup_base = commit_docs(repo, &project, &[], &[&doc_a0], "sup base");
        let sup_u = commit_docs(repo, &project, &[&sup_base], &[&doc_b_bind], "sup u");
        let sup_m1 =
            resolution_commit(repo, &project, &sup_base, &sup_u, &[&doc_b_bind], &[sup_id]);
        let left_tip = commit_docs(repo, &project, &[&sup_m1], &[&doc_b0], "left supersede");
        let sup_m2 =
            resolution_commit(repo, &project, &sup_base, &sup_u, &[&doc_b_bind], &[sup_id]);
        let right_tip = commit_docs(
            repo,
            &project,
            &[&sup_m2],
            &[&doc_a_bind],
            "right supersede",
        );

        let detected = classify_clean_merged_completed_docs(
            repo,
            &project,
            "refs/engram/data/engram-data",
            &left_tip,
            &right_tip,
            &BTreeMap::from([(sup_id, Some(doc_b0.clone()))]),
            &BTreeMap::from([(sup_id, Some(doc_a_bind.clone()))]),
            &BTreeMap::from([(sup_id, doc_b_bind.clone())]),
        )
        .unwrap();
        assert!(
            detected.contains_key(&sup_id),
            "superseded parent tips re-forming (B, binding) must be classified as refused"
        );

        // 7. `peer_refusal` must not abort when `incoming_parent` carries a
        // malformed task blob that the conflict editor repaired in `candidate`,
        // while still refusing an unverified acceptance edit on a valid peer
        // completed task in the same candidate.
        let malformed_id = WorkId(uuid::Uuid::now_v7());
        let valid_peer_id = WorkId(uuid::Uuid::now_v7());
        let repaired_completed = completed_doc(malformed_id, "Repaired", &["local criterion"]);
        let valid_peer_before = completed_doc(valid_peer_id, "Peer valid", &["peer criterion"]);
        let valid_peer_edited = completed_doc(valid_peer_id, "Peer valid", &["unverified edit"]);

        let peer_base_tree = write_engram_tree(repo, &project, &[&valid_peer_before]);
        let _ = peer_base_tree;
        std::fs::write(
            repo.join(".engram")
                .join("tasks")
                .join(format!("{}.json", malformed_id.0)),
            b"{\"title\":",
        )
        .unwrap();
        git_ok(repo, &["add", ".engram"]);
        let malformed_peer_tree = git_ok(repo, &["write-tree"]);
        let malformed_incoming = git_ok(
            repo,
            &[
                "commit-tree",
                &malformed_peer_tree,
                "-m",
                "malformed incoming task alongside valid completed task",
            ],
        );
        let local_clean = commit_docs(
            repo,
            &project,
            &[],
            &[&repaired_completed, &valid_peer_before],
            "local clean completed",
        );
        let repaired_candidate = commit_docs(
            repo,
            &project,
            &[&local_clean, &malformed_incoming],
            &[&repaired_completed, &valid_peer_before],
            "repair malformed incoming completed task",
        );
        let mut peer_state = SyncConflictState {
            invocation: Vec::new(),
            schema_version: 1,
            conflict_id: "conflict-malformed-peer".to_owned(),
            project_id: project.clone(),
            remote: "origin".to_owned(),
            branch: "engram-data".to_owned(),
            no_push: true,
            include_memories: false,
            origin_machine: None,
            sync_ref: "refs/engram/data/engram-data".to_owned(),
            local_parent: local_clean.clone(),
            import_parent: None,
            incoming_parent: malformed_incoming.clone(),
            conflict_worktree: repo.to_path_buf(),
            include_notes: false,
            memory_capable_required: false,
            conflicted_paths: Vec::new(),
            conflicted_path_count: 0,
            additional_task_conflicts: None,
            initial_task_changes: None,
            phase: crate::work_service::task_sync_conflict::ConflictPhase::Open,
            planned_merge_oid: None,
            publication_head: None,
            planned_import: None,
            opening: Default::default(),
            comparison: None,
            created_at: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
        };
        assert!(
            peer_refusal(repo, &peer_state, &repaired_candidate)
                .unwrap()
                .is_none(),
            "repairing a malformed incoming task into a valid completed task must not abort peer_refusal"
        );
        let unverified_candidate = commit_docs(
            repo,
            &project,
            &[&local_clean, &malformed_incoming],
            &[&repaired_completed, &valid_peer_edited],
            "repair malformed task but alter valid peer completed acceptance",
        );
        peer_state.local_parent = local_clean;
        let refusal = peer_refusal(repo, &peer_state, &unverified_candidate)
            .unwrap()
            .expect("unverified acceptance edit on valid peer task must still be refused");
        assert!(
            refusal.to_string().contains(&valid_peer_id.0.to_string()),
            "refusal should name the valid peer task, got: {refusal}"
        );
    }
}

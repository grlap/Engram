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
    ProjectId, WorkId,
    task_sync::{self, SharedCompletion, TaskDocument, git},
};

const SUBJECT: &str = "Merge shared project task data";
const MARKER: &str = "Engram-Completion-Choices-v1:";
// Unlike a Git content conflict, admission refuses one exact task after
// Git merges it cleanly. Never reinterpret an old choices list this way.
const REFUSAL: &str = "Engram-Completion-Refusal-v1:";
const FAST_FORWARD: &str = "Engram-Completion-Fast-Forward-v1:";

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

    fn admission(state: &SyncConflictState) -> Self {
        if state.fast_forward_refusal() {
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
                "Preserve the open conflict. Only if removal authorization permits cancellation and reopening, keep the files with `{}` and rerun sync on fresh inputs",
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
) -> Result<BTreeMap<WorkId, Resolution>> {
    let ids = local
        .iter()
        .filter_map(|(&id, entry)| {
            let task = entry.as_ref()?;
            let right = completion(incoming, id)?;
            ((super::task_sync_sync::is_git_conflict(state, id)
                || state.refused_completion() == Some(id))
                && (open(task)
                    || task
                        .completion
                        .as_ref()
                        .is_some_and(|left| !same_identity(left, right))))
            .then_some(id)
        })
        .collect::<BTreeSet<_>>();
    let mut decisions = BTreeMap::new();
    if ids.is_empty() {
        return Ok(decisions);
    }
    let bases = super::task_sync_sync::completion_bases(common, state).await?;
    let a = &state.local_parent;
    let b = &state.incoming_parent;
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
                        if state.refused_completion() == Some(id) {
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
    if let Some(id) = state.refused_completion()
        && matches!(decisions.get(&id), Some(Resolution::ChooseRefused))
    {
        let kind = ChoiceKind::admission(state);
        let gap = || {
            InvalidChoice::history(
                state,
                id,
                if kind == ChoiceKind::FastForward {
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
            kind,
        )
        .await
        .with_context(gap)?
        .ok_or_else(gap)?;
        ensure!(
            replay.bases.len() == bases.len()
                && bases.iter().all(|base| replay.bases.contains(base)),
            gap()
        );
    }
    Ok(decisions)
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
    if ids.is_empty() {
        return Ok(message);
    }
    let incoming = read(repo, &state.project_id, &state.incoming_parent, &ids)?;
    let completed = ids
        .iter()
        .copied()
        .filter(|&id| completion(&incoming, id).is_some())
        .collect::<BTreeSet<_>>();
    let local = read(repo, &state.project_id, &state.local_parent, &completed)?;
    let decisions = resolutions(repo, common, state, &local, &incoming).await?;
    for id in completed {
        let Some(right) = completion(&incoming, id) else {
            continue;
        };
        let refusal = |reason| InvalidChoice::retry(state, id, reason);
        if state.initial_task_changes.is_none()
            && completion(&local, id).is_some_and(|left| !same_identity(left, right))
        {
            return Err(InvalidChoice {
                task: id.0,
                conflict_id: state.conflict_id.clone(),
                reason: "Saved comparison lacks the original conflict paths",
                recovery: format!("Leave the conflict open unless removal authorization permits cancellation and reopening. Only if permitted, preserve files with `{}` and rerun sync on fresh inputs", state.abort_command(false)),
            }.into());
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
            (unmerged || state.refused_completion() == Some(id)) && !same_identity(left, right)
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
            _ if state.refused_completion() == Some(id) => {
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
        if message == SUBJECT {
            let marker = if matches!(decisions.get(&id), Some(Resolution::ChooseRefused)) {
                ChoiceKind::admission(state).marker()
            } else {
                MARKER
            };
            write!(
                message,
                "\n\n{marker} {} {} {tree}",
                state.local_parent, state.incoming_parent
            )?;
        }
        write!(message, " {}", id.0)?;
    }
    Ok(message)
}

fn completion(
    tasks: &BTreeMap<WorkId, Option<TaskDocument>>,
    id: WorkId,
) -> Option<&SharedCompletion> {
    tasks.get(&id)?.as_ref()?.completion.as_ref()
}

/// A choice back to the local bytes has no local delta. For the other
/// tasks in a clean-merge editor, check what the incoming peer would see
/// on fast-forward. Only a previous decision can authorize a replacement.
pub(super) fn peer_refusal(
    repo: &Path,
    state: &SyncConflictState,
    candidate: &str,
) -> Result<Option<InvalidChoice>> {
    let Some(selected) = state.refused_completion() else {
        return Ok(None);
    };
    let base = &state.incoming_parent;
    let paths = super::task_sync_sync::changed_task_paths(repo, base, candidate)?;
    let mut ids = paths
        .iter()
        .map(|path| git::task_path(path))
        .collect::<Result<BTreeSet<_>>>()?;
    ids.remove(&selected);
    if ids.is_empty() {
        return Ok(None);
    }
    let before = read(repo, &state.project_id, base, &ids)?;
    let after = read(repo, &state.project_id, candidate, &ids)?;
    let changed = ids
        .into_iter()
        .filter_map(|id| {
            let old = completion(&before, id)?;
            let new = completion(&after, id)?;
            (!same_identity(old, new)).then_some((id, (old, new)))
        })
        .collect::<BTreeMap<_, _>>();
    let accepted = find_choices(
        repo,
        &state.project_id,
        &state.sync_ref,
        base,
        candidate,
        changed.clone(),
    )?;
    Ok(changed.keys().find(|id| !accepted.contains_key(id)).map(|&id| {
        InvalidChoice::retry(state, id,
            "This task has no verified completion choice. Restore its incoming actor and completion time")
    }))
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
        let Some((kind, list)) = [
            ChoiceKind::Content,
            ChoiceKind::Divergent,
            ChoiceKind::FastForward,
        ]
        .into_iter()
        .find_map(|kind| {
            let marker = kind.marker();
            body.strip_prefix(&format!(
                "{SUBJECT}\n\n{marker} {left} {right} {} ",
                commit.tree
            ))
            .map(|list| (kind, list))
        }) else {
            continue;
        };
        let refused = kind != ChoiceKind::Content;
        if refused && list.split_whitespace().count() != 1 {
            continue;
        }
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
        // Reproduce Git's unmerged paths once for this parent pair. The
        // admission marker instead requires a clean task merge and an
        // agreed completed identity on the first parent.
        let Some(replay) = super::task_sync_sync::completion_conflicts(
            repo, project, sync_ref, left, right, kind,
        )?
        else {
            continue;
        };
        let eligible = candidates
            .iter()
            .filter_map(|&(id, _)| {
                (refused
                    || replay
                        .conflicts
                        .binary_search(&format!(".engram/tasks/{}.json", id.0))
                        .is_ok())
                .then_some(id)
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
    Ok(accepted)
}

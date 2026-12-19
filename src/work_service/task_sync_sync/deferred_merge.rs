//! Ownership of deferred active-task merge decisions across fresh admission,
//! in-transaction confirmation, post-commit updates, and pre-push rechecks.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

use anyhow::{Context, Result};

use super::{
    ActiveRunHold, LinkedHold, TaskLink, TaskLinks, TaskSyncRefusal, blocked_by_active_run,
    changed_held_planning, changed_task_paths, git, is_active_run_hold,
};
use crate::{
    ChildRequirement, ProjectId, WorkId,
    storage::{FolderDeltaOutcome, HeldClaim, TaskSyncTaskResult, TaskSyncTaskStatus},
};

/// The same validated merge tree must serve both decisions. A path absent
/// from the delta against the peer will publish exactly the peer's bytes.
pub(super) struct FreshMerge<'a> {
    incoming: &'a str,
    local: &'a str,
}

impl<'a> FreshMerge<'a> {
    pub(super) fn new(incoming: &'a str, local: &'a str) -> Self {
        Self { incoming, local }
    }

    pub(super) fn admit(
        &self,
        repo: &Path,
        candidate: &str,
        rejected: &[&TaskSyncTaskResult],
        outcome: &FolderDeltaOutcome,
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
            if is_active_run_hold(row) {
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
        merge.check_links(repo, &imported.project_id, outgoing)?;
        Ok((merge.held.len() == rejected.len()).then_some(merge))
    }
}

// Keep only the admitted graph, never task text. A follow-up export or a
// retry can change the commit that will actually be sent to the peer.
pub(super) struct DeferredMerge {
    candidate: String,
    incoming: String,
    held: BTreeSet<WorkId>,
    claims: BTreeMap<WorkId, HeldClaim>,
    retained_links: EndpointLinks,
    required_children: Vec<(WorkId, WorkId)>,
}

impl DeferredMerge {
    pub(super) fn held(&self) -> &BTreeSet<WorkId> {
        &self.held
    }

    /// Re-verify deferred holds inside the importer write transaction at the
    /// import cut before SQLite commits.
    pub(super) fn check_import(&self, outcome: &FolderDeltaOutcome) -> Result<()> {
        // A competing local edit can leave the Git path, task UUID and
        // active_run reason unchanged. Recheck the hold at the import cut.
        for row in &outcome.result.tasks {
            if !self.held.contains(&row.task) {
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
            if !is_active_run_hold(row) {
                return Err(blocked_by_active_run(
                    row.task,
                    "The original direct hold no longer applies",
                ));
            }
            check_direct_hold(outcome, row.task, self.claims.get(&row.task))?;
        }
        Ok(())
    }

    /// Update the deferred graph strictly after SQLite commits. Returns `true`
    /// while at least one deferred hold remains pending, or `false` once all
    /// deferred tasks have resolved.
    pub(super) fn record_committed(&mut self, outcome: &FolderDeltaOutcome) -> bool {
        self.held.retain(|id| outcome.head.pending.contains_key(id));
        if self.held.is_empty() {
            return false;
        }
        self.required_children
            .clone_from(&outcome.required_children);
        true
    }

    pub(super) fn recheck(
        &mut self,
        repo: &Path,
        project: &ProjectId,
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
        self.check_links(repo, project, outgoing)
    }

    fn check_links(
        &self,
        repo: &Path,
        project: &ProjectId,
        outgoing: BTreeSet<WorkId>,
    ) -> Result<()> {
        // Incremental admission has no decoded snapshot. Read both sets
        // of endpoints, including any outgoing removals.
        let roots = self.held.union(&outgoing).copied();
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
        let mut search = LinkSearch::new();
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
        for (starts, before) in [(&outgoing, &previous), (&self.held, &self.retained_links)] {
            for &id in starts {
                let edges = links
                    .forward
                    .get(&id)
                    .into_iter()
                    .chain(before.forward.get(&id))
                    .flatten();
                search.follow(&self.held, &outgoing, id, id, edges)?;
            }
        }
        if search.queue.is_empty() {
            return Ok(());
        }
        let held = self.held.clone();
        git::with_task_links(repo, project, &self.candidate, move |read| {
            search.finish(&held, &outgoing, read)
        })
    }
}

fn check_direct_hold(
    outcome: &FolderDeltaOutcome,
    id: WorkId,
    previous: Option<&HeldClaim>,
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
    project: &ProjectId,
    commit: &str,
    ids: impl IntoIterator<Item = WorkId>,
) -> Result<EndpointLinks> {
    let documents = git::read_tasks_at(repo, project, commit, ids, crate::operation_time::MINIMUM)?;
    let mut links = EndpointLinks::default();
    for (id, document) in documents {
        let Some(task) = document else { continue };
        if task.child_requirement == ChildRequirement::Required
            && let Some(parent) = task.parent_id
        {
            links.required_children.push((parent, id));
        }
        links.forward.insert(id, git::task_links(&task));
    }
    Ok(links)
}

// Search from both sets of endpoints in breadth-first order. Reaching a
// common ancestor alone proves no dependency, so keep visited sets separate.
// Endpoint sets are borrowed for read-only membership checks instead of copied.
struct LinkSearch {
    completion: TaskLinks,
    from_held: BTreeSet<WorkId>,
    from_outgoing: BTreeSet<WorkId>,
    queue: VecDeque<(WorkId, WorkId)>,
}

impl LinkSearch {
    fn new() -> Self {
        Self {
            completion: TaskLinks::new(),
            from_held: BTreeSet::new(),
            from_outgoing: BTreeSet::new(),
            queue: VecDeque::new(),
        }
    }

    fn follow<'a>(
        &mut self,
        held: &BTreeSet<WorkId>,
        outgoing: &BTreeSet<WorkId>,
        start: WorkId,
        owner: WorkId,
        edges: impl IntoIterator<Item = &'a TaskLink>,
    ) -> Result<()> {
        let (starts, ends, visited) = if held.contains(&start) {
            (held, outgoing, &mut self.from_held)
        } else {
            (outgoing, held, &mut self.from_outgoing)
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
            if !starts.contains(&target) && visited.insert(target) {
                self.queue.push_back((start, target));
            }
        }
        Ok(())
    }

    fn finish(
        &mut self,
        held: &BTreeSet<WorkId>,
        outgoing: &BTreeSet<WorkId>,
        read: &mut dyn FnMut(WorkId) -> Result<Vec<TaskLink>>,
    ) -> Result<()> {
        let mut links = TaskLinks::new();
        while let Some((start, owner)) = self.queue.pop_front() {
            let edges = match links.entry(owner) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(read(owner)?),
            };
            self.follow(held, outgoing, start, owner, edges.iter())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_link_search_stops_at_the_first_blocking_edge() {
        let [held, outgoing, bridge, unrelated] =
            [1, 2, 3, 4].map(|n| WorkId(uuid::Uuid::from_u128(n)));
        let held_set = BTreeSet::from([held]);
        let outgoing_set = BTreeSet::from([outgoing]);
        for direct in [true, false] {
            let mut search = LinkSearch::new();
            let target = if direct { held } else { bridge };
            let mut reads = Vec::new();
            let result = (|| {
                search.follow(
                    &held_set,
                    &outgoing_set,
                    outgoing,
                    outgoing,
                    &[("prerequisite", target)],
                )?;
                search.follow(
                    &held_set,
                    &outgoing_set,
                    held,
                    held,
                    &[("parent", unrelated)],
                )?;
                search.finish(&held_set, &outgoing_set, &mut |id| {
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
    fn deferred_link_search_keeps_visited_sets_independent_and_skips_same_side_revisits() {
        let [held, held_peer, outgoing, common, bridge] =
            [10, 11, 12, 13, 14].map(|n| WorkId(uuid::Uuid::from_u128(n)));
        let held_set = BTreeSet::from([held, held_peer]);
        let outgoing_set = BTreeSet::from([outgoing]);

        // Reaching a shared ancestor from both sides does not falsely block,
        // and same-side endpoint edges (held -> held_peer) are never re-queued.
        let mut benign = LinkSearch::new();
        let mut benign_reads = Vec::new();
        benign
            .follow(
                &held_set,
                &outgoing_set,
                outgoing,
                outgoing,
                &[("parent", common)],
            )
            .unwrap();
        benign
            .follow(
                &held_set,
                &outgoing_set,
                held,
                held,
                &[("parent", common), ("prerequisite", held_peer)],
            )
            .unwrap();
        benign
            .finish(&held_set, &outgoing_set, &mut |id| {
                benign_reads.push(id);
                Ok(Vec::new())
            })
            .unwrap();
        assert_eq!(benign_reads, vec![common]);

        // Visiting `common` from `held` first must not suppress `outgoing` from
        // walking through `common -> bridge -> held_peer`.
        let mut independent = LinkSearch::new();
        independent
            .follow(&held_set, &outgoing_set, held, held, &[("parent", common)])
            .unwrap();
        independent
            .follow(
                &held_set,
                &outgoing_set,
                outgoing,
                outgoing,
                &[("parent", common)],
            )
            .unwrap();
        let error = independent
            .finish(&held_set, &outgoing_set, &mut |id| {
                Ok(if id == common {
                    vec![("prerequisite", bridge)]
                } else if id == bridge {
                    vec![("prerequisite", held_peer)]
                } else {
                    Vec::new()
                })
            })
            .unwrap_err();
        let link = error.downcast_ref::<LinkedHold>().unwrap();
        assert_eq!(link.start, outgoing.0);
        assert_eq!(link.owner, bridge.0);
        assert_eq!(link.target, held_peer.0);
    }
}

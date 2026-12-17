//! Reconcile task publication for older Written heads that lack a journal.

use std::collections::{BTreeMap, BTreeSet};

use super::{FolderDeltaApply, FolderHead, baseline, graph, reconciliation};
use crate::{WorkId, storage::StoreError, task_sync::TaskDocument};

type Changes = BTreeMap<WorkId, Option<TaskDocument>>;

/// Recovered publications and discarded writes for a pre-journal folder head.
#[derive(Default)]
pub(crate) struct LegacyFolderWrites {
    pub(crate) shared: BTreeMap<WorkId, TaskDocument>,
    pub(crate) discarded: BTreeSet<WorkId>,
    pub(crate) written: BTreeMap<WorkId, Option<TaskDocument>>,
    pub(crate) uncertain_notes: BTreeMap<WorkId, BTreeSet<crate::ObjectId>>,
}

pub(super) struct Join {
    joined: Changes,
    deferred: Changes,
}

pub(super) fn join(
    transaction: &rusqlite::Transaction<'_>,
    request: &FolderDeltaApply<'_>,
    head: &FolderHead,
) -> Result<Join, StoreError> {
    let project = request.project;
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
    Ok(Join {
        joined: already_joined,
        deferred: deferred_shared,
    })
}

impl Join {
    pub(super) fn finish(
        self,
        transaction: &rusqlite::Transaction<'_>,
        request: &FolderDeltaApply<'_>,
        applied: &Changes,
        unapplied: &BTreeSet<WorkId>,
        changes: &Changes,
        published: &BTreeSet<WorkId>,
    ) -> Result<(), StoreError> {
        let project = request.project;
        // A task this host exported is shared once a commit carries it, so this
        // import records it in the baseline, and every later import decides its
        // changes and its removal as a member's: one the incoming commit holds as
        // this host wrote it joins with that document, and one whose incoming
        // change or removal admission held or refused joins with this host's
        // document, held. The exported set clears with this import, so a task left
        // out here would read as never published to every later one. An admitted
        // removal of one retires it, so no later export, rebuild included,
        // publishes it again.
        let mut recorded_changes = (*applied).clone();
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
            let captured = super::super::capture::capture_on_without_omissions(
                transaction,
                project,
                request.profile,
                joining,
            )?;
            for (id, task) in captured.documents {
                if let crate::task_sync::CapturedTask::Present(document) = task {
                    recorded_changes.insert(id, Some(*document));
                }
            }
        }
        // The shared documents held back above join now, beside the tasks they
        // name; an incoming change admission applied to one wins.
        recorded_changes.extend(
            self.deferred
                .into_iter()
                .filter(|(id, _)| !applied.contains_key(id)),
        );
        // A change admission applied as this host published it is in the
        // baseline already.
        recorded_changes.retain(|id, document| self.joined.get(id) != Some(&*document));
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
        Ok(())
    }
}

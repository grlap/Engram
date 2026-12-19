//! Admit a selected set of changed task documents into local planning.
//!
//! The strict delta writer and the ordinary incremental folder import share
//! this core: it captures the touched local, native and immutable-origin
//! components, classifies each change with the complete-folder field rules,
//! and applies the admitted changes in the caller's transaction. Nothing here
//! reads every task.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::Transaction;

use super::{
    baseline,
    closure::{component, graph::document_edges, native, overlay},
    folder_admission::{self, OriginGraph, Prospective},
    reconciliation,
};
use crate::{
    ActorContext, ProjectId, WorkGraphSnapshotItem, WorkId,
    storage::StoreError,
    task_sync::{
        self, ProjectDocument, TaskDocument, TaskGraphComponent, TaskSyncGraphView,
        TaskSyncRefusal, TaskTree, folder_plan, ledger::require, progress::ExportProfile,
        reconciliation::ReconciliationWorkBasis, shared::governing_equal,
    },
};

pub(in crate::storage::work::task_sync) fn snapshots(
    project: &ProjectId,
    scope: &TaskGraphComponent,
) -> Result<HashMap<WorkId, WorkGraphSnapshotItem>, StoreError> {
    let tree = TaskTree {
        project: ProjectDocument {
            format: task_sync::FORMAT.into(),
            project_id: project.clone(),
            notes_included: scope.notes_included,
        },
        tasks: scope.documents.values().cloned().collect(),
    };
    let snapshots = tree
        .snapshots()?
        .into_iter()
        .map(|item| (item.work_id, item))
        .collect::<HashMap<_, _>>();
    require(
        scope
            .expected_roots
            .iter()
            .all(|(id, root)| snapshots.get(id).is_some_and(|item| item.root_id == *root)),
        "connected graph root differs from its native or original binding",
    )?;
    Ok(snapshots)
}

/// Admit `changes` against the local planning they touch. `unchanged` is the
/// caller's own freshness check over every task the capture read, called
/// before any classification. With `allow_partial`, a task that cannot take
/// its change is held or refused by name while the others apply, as a folder
/// import does; without it, any such task refuses the whole change. A task in
/// `published` may be removed like one the baseline holds. Returns the
/// reconciliation bases captured before the change and the application.
#[allow(
    clippy::too_many_arguments,
    reason = "the strict delta writer and the ordinary folder import supply their own freshness checks beside the captured change"
)]
pub(in crate::storage::work::task_sync) fn admit_on(
    transaction: &Transaction<'_>,
    project: &ProjectId,
    profile: &ExportProfile,
    publication_profile: &ExportProfile,
    actor: &ActorContext,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
    seeds: BTreeSet<WorkId>,
    published: &BTreeSet<WorkId>,
    preserve_planning: BTreeSet<WorkId>,
    completion_choices: Option<&BTreeMap<WorkId, task_sync::SharedCompletion>>,
    acceptance_choices: Option<&BTreeSet<WorkId>>,
    unchanged: impl FnOnce(BTreeSet<WorkId>) -> Result<(), StoreError>,
    now: chrono::DateTime<chrono::Utc>,
    allow_partial: bool,
    sync_title_exclusions: Option<&BTreeSet<WorkId>>,
) -> Result<(Vec<ReconciliationWorkBasis>, folder_admission::Application), StoreError> {
    let local = overlay::capture_published_on(transaction, project, changes, published)?;
    let durable = native::capture_on(transaction, project, profile, seeds.clone())?;
    let native_snapshots = snapshots(project, &durable)?;
    unchanged(
        durable
            .documents
            .keys()
            .chain(&durable.missing)
            .chain(local.before.documents.keys())
            .chain(&local.before.missing)
            .copied()
            .collect(),
    )?;
    admit_captured_on(
        transaction,
        project,
        profile,
        publication_profile,
        actor,
        changes,
        seeds,
        published,
        CapturedComponent {
            durable,
            native_snapshots,
            after: local.after,
            record_shared_updates: true,
            preserve_planning,
            sync_title_exclusions,
        },
        completion_choices,
        acceptance_choices,
        now,
        allow_partial,
    )
}

/// Apply selected documents to native planning without replacing the folder
/// membership graph. Related Git documents are comparison context only.
pub(super) fn admit_import_on(
    transaction: &Transaction<'_>,
    head: &super::folder_head::FolderHead,
    profile: &ExportProfile,
    actor: &ActorContext,
    selection: &crate::task_sync::git::ImportTaskSelection,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<folder_admission::Application, StoreError> {
    let project = &head.project_id;
    let mut changes = selection.tasks.clone();
    for (&id, document) in &changes {
        let Some(document) = document else {
            return Err(TaskSyncRefusal::InvalidGraph.invalid(format!(
                "selected task {} does not exist in the committed folder",
                id.0
            )));
        };
        for (relation, target) in document_edges(document) {
            if !changes.contains_key(&target)
                && selection
                    .related
                    .get(&target)
                    .and_then(Option::as_ref)
                    .is_none()
            {
                return Err(TaskSyncRefusal::InvalidGraph.invalid(format!(
                    "selected task {} has an unresolved {relation} {} in the committed folder",
                    id.0, target.0
                )));
            }
        }
    }
    let seeds = overlay::seeds(&changes)?;
    let durable = native::capture_on(transaction, project, profile, seeds.clone())?;
    let prior = baseline::entries(
        transaction,
        project,
        changes.keys().chain(selection.related.keys()).copied(),
    )?;
    let mut keep_local = Vec::new();
    for (&id, incoming) in &changes {
        let incoming = incoming
            .as_ref()
            .expect("missing selected tasks refused above");
        let recorded = prior.get(&id);
        let base = recorded.and_then(|entry| entry.document.as_ref());
        if recorded.is_some_and(|entry| entry.document.is_none()) {
            return Err(TaskSyncRefusal::IdCollision.invalid(format!(
                "selected task {} was retired from this exchange",
                id.0
            )));
        }
        let current = durable.documents.get(&id);
        if current == Some(incoming) {
            continue;
        }
        if head.pending.contains_key(&id) {
            return Err(TaskSyncRefusal::ImportConflict.invalid(format!(
                "selected task {} awaits ordinary import; reconcile that task before changing it",
                id.0
            )));
        }
        let Some(current) = current else {
            continue;
        };
        if governing_equal(current, incoming)
            || base.is_some_and(|base| governing_equal(current, base))
        {
            continue;
        }
        if let Some(base) = base.filter(|base| governing_equal(incoming, base)) {
            if base.notes != incoming.notes
                || base.decisions != incoming.decisions
                || base.activity != incoming.activity
            {
                return Err(shared_update_refusal(id));
            }
            keep_local.push(id);
            continue;
        }
        return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
            "selected task {} conflicts with local planning; preserve or reconcile it before retrying",
            id.0
        )));
    }
    for id in &keep_local {
        changes.remove(id);
    }
    for document in changes.values().flatten() {
        for (relation, target) in document_edges(document) {
            if changes.contains_key(&target) {
                continue;
            }
            let source = selection
                .related
                .get(&target)
                .or_else(|| selection.tasks.get(&target))
                .and_then(Option::as_ref)
                .expect("missing relation documents refused above");
            let Some(local) = durable.documents.get(&target) else {
                return Err(TaskSyncRefusal::InvalidGraph.invalid(format!(
                    "selected task {} has an unresolved {relation} {} locally; include that task in the selection",
                    document.id.0, target.0
                )));
            };
            if prior
                .get(&target)
                .is_some_and(|entry| entry.document.is_none())
            {
                return Err(TaskSyncRefusal::InvalidGraph.invalid(format!(
                    "selected task {} has a {relation} {} retired from this exchange",
                    document.id.0, target.0
                )));
            }
            if !governing_equal(local, source) {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                    "selected task {} has a {relation} {} with different local planning; reconcile it first",
                    document.id.0, target.0
                )));
            }
        }
    }
    let native_snapshots = snapshots(project, &durable)?;
    let native_overlay = overlay::overlay(project, durable, &changes)?;
    let publication_profile = ExportProfile {
        origin_machine: head.profile.origin_machine.clone(),
        ..profile.clone()
    };
    let (_, mut application) = admit_captured_on(
        transaction,
        project,
        profile,
        &publication_profile,
        actor,
        &changes,
        seeds,
        &BTreeSet::new(),
        CapturedComponent {
            durable: native_overlay.before,
            native_snapshots,
            after: native_overlay.after,
            record_shared_updates: false,
            preserve_planning: BTreeSet::new(),
            sync_title_exclusions: None,
        },
        None,
        None,
        now,
        false,
    )?;
    application.tasks.extend(
        keep_local
            .into_iter()
            .map(|task| super::TaskSyncTaskResult {
                task,
                status: super::TaskSyncTaskStatus::Applied,
                reason: Some("retained_local".into()),
                detail: Some(
                    "the committed planning is unchanged from the ordinary baseline".into(),
                ),
                completed_conflict: None,
                other_blockers: Vec::new(),
            }),
    );
    application.tasks.sort_by_key(|row| row.task);
    Ok(application)
}

struct CapturedComponent<'a> {
    durable: TaskGraphComponent,
    native_snapshots: HashMap<WorkId, WorkGraphSnapshotItem>,
    after: BTreeMap<WorkId, TaskDocument>,
    record_shared_updates: bool,
    preserve_planning: BTreeSet<WorkId>,
    sync_title_exclusions: Option<&'a BTreeSet<WorkId>>,
}

fn shared_update_refusal(id: WorkId) -> StoreError {
    TaskSyncRefusal::ImportConflict.invalid(format!(
        "selected task {} differs in shared notes, portable planning decisions, activity or completion text; use ordinary import to reconcile shared history",
        id.0
    ))
}

fn shared_disposal_refusal(id: WorkId) -> StoreError {
    TaskSyncRefusal::ImportConflict.invalid(format!(
        "selected task {} differs in shared disposal reconciliation; use ordinary import to reconcile shared disposals",
        id.0
    ))
}

#[allow(
    clippy::too_many_arguments,
    reason = "shared admission of the captured destination component"
)]
fn admit_captured_on(
    transaction: &Transaction<'_>,
    project: &ProjectId,
    profile: &ExportProfile,
    publication_profile: &ExportProfile,
    actor: &ActorContext,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
    seeds: BTreeSet<WorkId>,
    published: &BTreeSet<WorkId>,
    component: CapturedComponent<'_>,
    completion_choices: Option<&BTreeMap<WorkId, task_sync::SharedCompletion>>,
    acceptance_choices: Option<&BTreeSet<WorkId>>,
    now: chrono::DateTime<chrono::Utc>,
    allow_partial: bool,
) -> Result<(Vec<ReconciliationWorkBasis>, folder_admission::Application), StoreError> {
    let CapturedComponent {
        durable,
        mut native_snapshots,
        after,
        record_shared_updates,
        preserve_planning,
        sync_title_exclusions,
    } = component;
    let origins = component::capture(
        transaction,
        project,
        TaskSyncGraphView::Origin,
        seeds.clone(),
    )?;
    snapshots(project, &origins)?;
    let previous = baseline::entries(transaction, project, changes.keys().copied())?;
    let current = durable
        .documents
        .iter()
        .filter(|(id, _)| {
            previous
                .get(id)
                .is_none_or(|entry| entry.document.is_some())
        })
        .map(|(id, task)| (*id, task.clone()))
        .collect();
    let project_document = ProjectDocument {
        format: task_sync::FORMAT.into(),
        project_id: project.clone(),
        notes_included: profile.include_notes,
    };
    let members = previous
        .iter()
        .filter(|(_, entry)| entry.document.is_some())
        .map(|(id, _)| *id)
        .chain(
            published
                .iter()
                .filter(|id| !previous.contains_key(*id))
                .copied(),
        )
        .collect();
    let plan = folder_plan::plan_selected_preserving(
        &project_document,
        &current,
        changes,
        &members,
        &preserve_planning,
        completion_choices,
    )?;
    if !record_shared_updates {
        for task in &plan.tasks {
            if let folder_plan::TaskDelta::Changed(change) = &task.delta {
                if change.shared {
                    return Err(shared_update_refusal(task.id));
                }
                if change.shared_disposal {
                    return Err(shared_disposal_refusal(task.id));
                }
            }
        }
    }
    let local_tree = TaskTree {
        project: project_document.clone(),
        tasks: after.into_values().collect(),
    };
    let local_snapshots = local_tree
        .snapshots()?
        .into_iter()
        .map(|item| (item.work_id, item))
        .collect::<HashMap<_, _>>();
    for id in plan
        .additions()
        .chain(plan.changed_ids())
        .filter(|id| !preserve_planning.contains(id))
    {
        native_snapshots.insert(
            id,
            local_snapshots
                .get(&id)
                .cloned()
                .ok_or_else(|| super::invalid("added task snapshot missing"))?,
        );
    }
    let mut resolved = durable.documents.clone();
    for (id, next) in changes {
        if let Some(task) = next {
            resolved.insert(*id, task.clone());
        } else {
            resolved.remove(id);
        }
    }
    reconciliation::validate_current_heads_on(
        transaction,
        project,
        durable.documents.keys().copied(),
    )?;
    let before = if durable.documents.is_empty() {
        Vec::new()
    } else {
        reconciliation::capture_affected_on(
            transaction,
            project,
            &durable.documents.keys().copied().collect::<Vec<_>>(),
        )?
    };
    let mut prospective = Prospective::from_documents(
        &project_document,
        durable
            .documents
            .iter()
            .map(|(id, task)| (*id, task))
            .collect(),
        resolved.iter().map(|(id, task)| (*id, task)).collect(),
        durable.expected_roots.clone().into_iter().collect(),
        native_snapshots,
    );
    prospective.profile = publication_profile.clone();
    prospective.preserve_planning = preserve_planning;
    prospective.sync_title_exclusions = sync_title_exclusions;
    if let Some(choices) = acceptance_choices {
        prospective.acceptance_choices.clone_from(choices);
    }
    let original = OriginGraph {
        documents: origins.documents.into_values().collect(),
        notes_included: origins.notes_included,
    };
    let mut application = folder_admission::apply_on(
        transaction,
        &plan,
        &prospective,
        Some(&original),
        || {
            Ok(durable
                .documents
                .iter()
                .map(|(id, task)| (*id, task.clone()))
                .collect())
        },
        || {
            let after = native::capture_on(transaction, project, profile, seeds)?;
            require(
                folder_admission::dependency_cycles(
                    &after.documents.into_values().collect::<Vec<_>>(),
                )
                .is_empty(),
                "applied delta creates a durable dependency cycle",
            )
        },
        actor,
        now,
        allow_partial,
    )?;
    // A parent depends on its required children, but only the child file
    // names the parent. Reuse the complete touched components already
    // validated above, including the incoming changes to pending tasks.
    if !application.direct_run_holds.is_empty() {
        application.required_children = local_tree
            .tasks
            .iter()
            .filter(|task| task.child_requirement == crate::ChildRequirement::Required)
            .filter_map(|task| Some((task.parent_id?, task.id)))
            .collect();
    }
    Ok((before, application))
}

//! Pure classification of a resolved task folder against an enrolled
//! destination's current shared planning.
//!
//! The planner reads three inputs and touches no store: the destination's
//! current export, the human-resolved tree, and the task ids of the last
//! applied exchange baseline. It decides only what the resolved tree asks to
//! change. Whether an admitted kind of change may apply to a given task here
//! (claims, runs, completion, provenance, identity) is a separate admission
//! question, answered inside the applying transaction.
//!
//! Applicable deltas are additions, omissions of enrolled members, scalar
//! and relation edits of tasks both sides hold, and a reported completion,
//! cancellation or supersession of a task this side holds open. Every other
//! requested delta is classified with a named reason. Admission can leave it
//! unapplied and report it without dropping the folder's independent changes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::BuildHasher;

use super::{ProjectDocument, SharedBlocker, TaskDocument, TaskSyncRefusal, TaskTree};
use crate::{WorkId, domain::WorkRevisionPatch, storage::StoreError};

/// Every requested delta, classified.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeltaPlan {
    /// Requested changes to the project document. None is applicable.
    pub project: Vec<ProjectChange>,
    /// One entry for each task id the destination or the resolved tree
    /// holds, in task-id order.
    pub tasks: Vec<PlannedTask>,
}

/// One task's classification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedTask {
    pub id: WorkId,
    pub delta: TaskDelta,
}

impl PlannedTask {
    /// Whether the task stays exactly as the destination holds it.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        matches!(self.delta, TaskDelta::Unchanged | TaskDelta::RetainedLocal)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskDelta {
    /// Both sides hold the same document.
    Unchanged,
    /// A task the destination holds outside the last applied exchange,
    /// which the resolved tree omits. Omission is not deletion: the task
    /// stays as it is and does not join the exchange.
    RetainedLocal,
    /// Both sides hold the task and its document differs.
    Changed(Box<TaskChange>),
    /// The resolved tree adds a task the destination does not hold.
    Added,
    /// The resolved tree omits a task of the last applied exchange.
    /// Storage admission decides whether it may be retired here.
    Deleted,
}

/// What a resolved document changes in a task both sides hold: its scalar
/// fields, net relation sets, and unsupported changed fields. The parts stay
/// together so that a
/// change of several kinds is judged once, as one change to one task.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent change flags classified in one folder comparison"
)]
pub struct TaskChange {
    /// Changed planning fields, admitted through the ordinary revision writer.
    pub scalar: Option<ScalarChange>,
    /// Net changes to prerequisite and blocker sets, preserving blocker ids.
    pub relations: RelationChange,
    /// An incoming completed outcome, with no local seal or evidence credit.
    pub reported_completion: bool,
    /// An incoming cancellation or supersession of a task this store holds
    /// Open: its lifecycle, replacement and reason, as the resolved document
    /// carries them.
    pub reported_disposal: bool,
    /// Monotonic shared-planning disposal reconciliation of an already-disposed
    /// local task (same-state reason update or `Cancelled -> Superseded`),
    /// leaving native `Disposed` history and revisions untouched.
    pub shared_disposal: bool,
    /// Additive notes or monotonic informational activity, never runtime state.
    pub shared: bool,
    /// The other changed fields, in document order.
    pub unsupported: Vec<TaskField>,
}

/// An ephemeral plan only; original imported documents are never rewritten.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelationChange {
    pub prerequisite_additions: Vec<WorkId>,
    pub prerequisite_removals: Vec<WorkId>,
    pub blocker_additions: Vec<SharedBlocker>,
    pub blocker_removals: Vec<String>,
    pub blocker_rewrites: Vec<String>,
}

impl RelationChange {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prerequisite_additions.is_empty()
            && self.prerequisite_removals.is_empty()
            && self.blocker_additions.is_empty()
            && self.blocker_removals.is_empty()
            && self.blocker_rewrites.is_empty()
    }
}

impl TaskChange {
    /// Whether every changed field is one this exchange applies.
    #[must_use]
    pub fn is_applicable(&self) -> bool {
        self.unsupported.is_empty()
    }

    /// Shared notes and activity have their own admission checks.
    pub(crate) fn changes_only_title_planning(&self) -> bool {
        self.unsupported.is_empty()
            && self.relations.is_empty()
            && !self.reported_completion
            && !self.reported_disposal
            && !self.shared_disposal
            && self.scalar.as_ref().is_none_or(ScalarChange::is_title_only)
    }
}

/// The scalar fields a resolved task changes, each carrying its new value.
/// A field left unchanged is `None`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScalarChange {
    pub title: Option<String>,
    pub outcome: Option<String>,
    pub priority: Option<i32>,
    pub acceptance: Option<Vec<String>>,
    pub acceptance_bindings: Option<Vec<crate::domain::AcceptanceBinding>>,
    pub labels: Option<Vec<String>>,
    pub assigned_to: Option<Option<String>>,
}

impl ScalarChange {
    fn is_title_only(&self) -> bool {
        self.title.is_some()
            && self.outcome.is_none()
            && self.priority.is_none()
            && self.acceptance.is_none()
            && self.acceptance_bindings.is_none()
            && self.labels.is_none()
            && self.assigned_to.is_none()
    }

    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.outcome.is_none()
            && self.priority.is_none()
            && self.acceptance.is_none()
            && self.acceptance_bindings.is_none()
            && self.labels.is_none()
            && self.assigned_to.is_none()
    }

    /// The same change as an ordinary planning revision patch.
    #[must_use]
    pub fn patch(&self) -> WorkRevisionPatch {
        WorkRevisionPatch {
            title: self.title.clone(),
            outcome: self.outcome.clone(),
            priority: self.priority,
            acceptance: self.acceptance.clone(),
            acceptance_bindings: self.acceptance_bindings.clone(),
            labels: self.labels.clone(),
            assigned_to: self.assigned_to.clone().flatten(),
            clear_assignment: self.assigned_to == Some(None),
            ..WorkRevisionPatch::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectChange {
    /// The resolved tree changes whether shared notes are included.
    NotesProfile,
}

impl ProjectChange {
    /// A stable machine-readable name of the change.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotesProfile => "notes_profile",
        }
    }
}

/// A task document field outside the scalar ones, named as its document
/// spells it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskField {
    ExternalRef,
    Acceptance,
    AcceptanceBindings,
    EvaluationMode,
    Kind,
    Labels,
    AssignedTo,
    DeferredUntil,
    Lifecycle,
    ParentId,
    ChildRequirement,
    Prerequisites,
    Blockers,
    SupersededBy,
    DisposalReason,
    Completion,
    Notes,
    Activity,
}

impl TaskField {
    /// The field's name in the task document.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExternalRef => "external_ref",
            Self::Acceptance => "acceptance",
            Self::AcceptanceBindings => "acceptance_bindings",
            Self::EvaluationMode => "evaluation_mode",
            Self::Kind => "kind",
            Self::Labels => "labels",
            Self::AssignedTo => "assigned_to",
            Self::DeferredUntil => "deferred_until",
            Self::Lifecycle => "lifecycle",
            Self::ParentId => "parent_id",
            Self::ChildRequirement => "child_requirement",
            Self::Prerequisites => "prerequisites",
            Self::Blockers => "blockers",
            Self::SupersededBy => "superseded_by",
            Self::DisposalReason => "disposal_reason",
            Self::Completion => "completion",
            Self::Notes => "notes",
            Self::Activity => "activity",
        }
    }
}

impl DeltaPlan {
    /// Whether nothing is requested: no project change and no task delta.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        self.project.is_empty() && self.tasks.iter().all(PlannedTask::is_unchanged)
    }

    /// Whether every requested delta is of a kind this exchange applies:
    /// an addition, enrolled removal, scalar or relation edit, or a reported
    /// completion, cancellation or supersession. Admission may still refuse it.
    #[must_use]
    pub fn is_applicable(&self) -> bool {
        self.project.is_empty()
            && self.tasks.iter().all(|task| match &task.delta {
                TaskDelta::Unchanged
                | TaskDelta::RetainedLocal
                | TaskDelta::Added
                | TaskDelta::Deleted => true,
                TaskDelta::Changed(change) => change.is_applicable(),
            })
    }

    /// The applicable scalar edits, in task-id order.
    pub fn scalar_changes(&self) -> impl Iterator<Item = (WorkId, &ScalarChange)> {
        self.tasks.iter().filter_map(|task| match &task.delta {
            TaskDelta::Changed(change) if change.is_applicable() => {
                change.scalar.as_ref().map(|scalar| (task.id, scalar))
            }
            _ => None,
        })
    }

    /// The tasks the resolved tree adds, in task-id order.
    pub fn additions(&self) -> impl Iterator<Item = WorkId> + '_ {
        self.tasks
            .iter()
            .filter(|task| task.delta == TaskDelta::Added)
            .map(|task| task.id)
    }

    /// Existing owners with net relation changes, in task-id order.
    pub fn relation_changes(&self) -> impl Iterator<Item = (WorkId, &RelationChange)> {
        self.tasks.iter().filter_map(|task| match &task.delta {
            TaskDelta::Changed(change)
                if change.is_applicable() && !change.relations.is_empty() =>
            {
                Some((task.id, &change.relations))
            }
            _ => None,
        })
    }

    pub fn changed_ids(&self) -> impl Iterator<Item = WorkId> + '_ {
        self.tasks.iter().filter_map(|task| match &task.delta {
            TaskDelta::Changed(change) if change.is_applicable() => Some(task.id),
            _ => None,
        })
    }
}

/// Classifies what `resolved` asks of an enrolled destination whose current
/// shared planning export is `current`, given the task ids of the
/// destination's last applied exchange baseline.
///
/// The destination holds a baseline, so even an empty current export is
/// compared task by task: every task the resolved tree holds is then an
/// addition. Only a destination with no baseline takes the empty-graph
/// import, and it never reaches this planner.
///
/// A destination task the resolved tree omits is a deletion only when the
/// last applied exchange held it; otherwise it is a host-local task and is
/// retained. `resolved` must pass the stored-tree rules, which already
/// require normalized title and outcome text and a priority from 0 through
/// 4, so each scalar value it carries is exactly the value an applied
/// revision stores.
///
/// # Errors
///
/// Refuses a resolved tree that is not a valid task graph, a scalar value
/// the ordinary revision rules refuse, and a resolved tree for another
/// project.
pub fn plan<S: BuildHasher>(
    current: &TaskTree,
    resolved: &TaskTree,
    membership: &HashSet<WorkId, S>,
) -> Result<DeltaPlan, StoreError> {
    plan_preserving_local(current, resolved, membership, &BTreeSet::new())
}

/// Like [`plan`], except tasks in `preserve_local` stay untouched as
/// [`TaskDelta::RetainedLocal`] because the incoming folder carries this
/// store's own earlier rebuild document for them while local SQLite has
/// newer post-rebuild edits.
pub(crate) fn plan_preserving_local<S: BuildHasher>(
    current: &TaskTree,
    resolved: &TaskTree,
    membership: &HashSet<WorkId, S>,
    preserve_local: &BTreeSet<WorkId>,
) -> Result<DeltaPlan, StoreError> {
    resolved
        .validate_stored()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if resolved.project.project_id != current.project.project_id {
        return Err(TaskSyncRefusal::OriginMismatch
            .invalid("task folder project does not match the destination"));
    }
    let incoming = resolved
        .tasks
        .iter()
        .map(|task| (task.id.0, task))
        .collect::<BTreeMap<_, _>>();
    let mut deltas = BTreeMap::new();
    for held in &current.tasks {
        let delta = if preserve_local.contains(&held.id) {
            TaskDelta::RetainedLocal
        } else {
            match incoming.get(&held.id.0) {
                Some(incoming) => compare(held, incoming)?,
                None if membership.contains(&held.id) => TaskDelta::Deleted,
                None => TaskDelta::RetainedLocal,
            }
        };
        deltas.insert(held.id.0, delta);
    }
    for id in incoming.keys() {
        deltas.entry(*id).or_insert(TaskDelta::Added);
    }
    let project = if current.project.notes_included == resolved.project.notes_included {
        Vec::new()
    } else {
        vec![ProjectChange::NotesProfile]
    };
    Ok(DeltaPlan {
        project,
        tasks: deltas
            .into_iter()
            .map(|(id, delta)| PlannedTask {
                id: WorkId(id),
                delta,
            })
            .collect(),
    })
}

/// Classify explicit local delta keys using the same field rules as a complete
/// folder. Context documents omitted from `changes` never request deletion.
/// The caller must independently admit the complete connected graphs and
/// prove the baseline membership under its writer; this is pure classification.
///
/// # Errors
/// Refuses malformed selected documents, mismatched map keys, excessive input,
/// and removal of a missing or unenrolled local task.
pub fn plan_selected(
    project: &ProjectDocument,
    current: &BTreeMap<WorkId, TaskDocument>,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
    membership: &BTreeSet<WorkId>,
) -> Result<DeltaPlan, StoreError> {
    plan_selected_preserving(
        project,
        current,
        changes,
        membership,
        &BTreeSet::new(),
        None,
    )
}

/// Classify the peer's own document, using only its shared fields for tasks
/// whose incoming governing planning this host has already applied.
pub(crate) fn plan_selected_preserving(
    project: &ProjectDocument,
    current: &BTreeMap<WorkId, TaskDocument>,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
    membership: &BTreeSet<WorkId>,
    preserve_planning: &BTreeSet<WorkId>,
    completion_choices: Option<&BTreeMap<WorkId, super::SharedCompletion>>,
) -> Result<DeltaPlan, StoreError> {
    if current.len() > 200_000 || changes.len() > 200_000 || membership.len() > 200_000 {
        return Err(
            TaskSyncRefusal::InvalidGraph.invalid("selected planning exceeds supported bound")
        );
    }
    super::validate_selected_documents(project, current.values())
        .and_then(|()| {
            super::validate_selected_documents(project, changes.values().filter_map(Option::as_ref))
        })
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if current.iter().any(|(id, task)| id != &task.id)
        || changes
            .iter()
            .any(|(id, task)| task.as_ref().is_some_and(|task| id != &task.id))
    {
        return Err(TaskSyncRefusal::InvalidGraph.invalid("selected planning task key differs"));
    }
    let mut tasks = Vec::with_capacity(changes.len());
    for (id, next) in changes {
        let delta = match (current.get(id), next) {
            // Validate against retained history even when the visible export
            // of the local task filters out otherwise retained members.
            (Some(_), Some(_)) if preserve_planning.contains(id) => {
                TaskDelta::Changed(Box::new(TaskChange {
                    shared: true,
                    ..TaskChange::default()
                }))
            }
            (Some(held), Some(next)) => {
                if let Some(previous) = completion_choices.and_then(|choices| choices.get(id)) {
                    // The caller verified the competing versions in Git. Check the
                    // losing version against the actual store under its writer.
                    // Compare every other field under the usual admission rules.
                    if held.completion.as_ref() != Some(previous) {
                        return Err(TaskSyncRefusal::DivergentPlanning
                            .invalid(format!("completion changed while resolving task {}", id.0)));
                    }
                    compare_fields(held, next, true)?
                } else {
                    compare(held, next)?
                }
            }
            (None, Some(_)) => TaskDelta::Added,
            (Some(_), None) if membership.contains(id) => TaskDelta::Deleted,
            (_, None) => {
                return Err(TaskSyncRefusal::InvalidGraph
                    .invalid("selected planning removes a missing or unenrolled task"));
            }
        };
        tasks.push(PlannedTask { id: *id, delta });
    }
    Ok(DeltaPlan {
        project: Vec::new(),
        tasks,
    })
}

fn compare(held: &TaskDocument, incoming: &TaskDocument) -> Result<TaskDelta, StoreError> {
    compare_fields(held, incoming, false)
}

/// Both operands describe the same open task with at most a governing title
/// change. Compare relation sets as the import planner does, without
/// attempting to validate a revision from a potentially discarded operand.
pub(crate) fn same_open_planning_except_title(base: &TaskDocument, other: &TaskDocument) -> bool {
    if base.id != other.id
        || base.lifecycle != crate::WorkLifecycle::Open
        || other.lifecycle != crate::WorkLifecycle::Open
    {
        return false;
    }
    match diff_fields(base, other, false) {
        TaskDelta::Unchanged => true,
        TaskDelta::Changed(change) => change.changes_only_title_planning(),
        _ => false,
    }
}

fn compare_fields(
    held: &TaskDocument,
    incoming: &TaskDocument,
    completion_chosen: bool,
) -> Result<TaskDelta, StoreError> {
    let delta = diff_fields(held, incoming, completion_chosen);
    if let TaskDelta::Changed(change) = &delta
        && change.unsupported.is_empty()
        && let Some(scalar) = &change.scalar
    {
        // The ordinary revision rules, applied to exactly the values stored.
        crate::storage::validate_revision_patch(&scalar.patch())
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    }
    Ok(delta)
}

fn diff_fields(held: &TaskDocument, incoming: &TaskDocument, completion_chosen: bool) -> TaskDelta {
    macro_rules! changed_fields {
        ($($field:ident => $name:ident),+ $(,)?) => {
            [$((TaskField::$name, *$field != incoming.$field)),+]
        };
    }
    // Destructured whole, so a new document field cannot compile until it is
    // classified here.
    let TaskDocument {
        id: _,
        external_ref,
        title,
        outcome,
        acceptance,
        acceptance_bindings,
        evaluation_mode,
        kind,
        priority,
        labels,
        assigned_to,
        deferred_until,
        lifecycle,
        parent_id,
        child_requirement,
        prerequisites: _,
        blockers: _,
        superseded_by,
        disposal_reason,
        completion,
        notes,
        decisions,
        activity,
    } = held;
    let reported_completion = incoming.lifecycle == crate::WorkLifecycle::Completed
        && matches!(
            held.lifecycle,
            crate::WorkLifecycle::Open | crate::WorkLifecycle::Proposed
        )
        && incoming.completion.is_some();
    // A peer's cancellation or supersession of work this store still holds
    // Open. The stored-tree rules already bind the lifecycle, replacement and
    // reason together; a completion change stays unsupported beside it.
    let reported_disposal = matches!(
        incoming.lifecycle,
        crate::WorkLifecycle::Cancelled | crate::WorkLifecycle::Superseded
    ) && held.lifecycle == crate::WorkLifecycle::Open;
    let shared_disposal = matches!(
        held.lifecycle,
        crate::WorkLifecycle::Cancelled | crate::WorkLifecycle::Superseded
    ) && matches!(
        incoming.lifecycle,
        crate::WorkLifecycle::Cancelled | crate::WorkLifecycle::Superseded
    ) && (held.lifecycle != incoming.lifecycle
        || held.superseded_by != incoming.superseded_by
        || held.disposal_reason != incoming.disposal_reason)
        && incoming
            .disposal_reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
        && match (held.lifecycle, incoming.lifecycle) {
            (crate::WorkLifecycle::Cancelled, crate::WorkLifecycle::Cancelled) => {
                held.superseded_by.is_none() && incoming.superseded_by.is_none()
            }
            (crate::WorkLifecycle::Superseded, crate::WorkLifecycle::Superseded) => {
                held.superseded_by.is_some() && held.superseded_by == incoming.superseded_by
            }
            (crate::WorkLifecycle::Cancelled, crate::WorkLifecycle::Superseded) => {
                held.superseded_by.is_none()
                    && incoming
                        .superseded_by
                        .is_some_and(|target| target != held.id)
            }
            (crate::WorkLifecycle::Superseded, crate::WorkLifecycle::Cancelled)
            | (
                crate::WorkLifecycle::Proposed
                | crate::WorkLifecycle::Open
                | crate::WorkLifecycle::Completed,
                _,
            )
            | (
                _,
                crate::WorkLifecycle::Proposed
                | crate::WorkLifecycle::Open
                | crate::WorkLifecycle::Completed,
            ) => false,
        };
    let shared_completion_changed = held.lifecycle == crate::WorkLifecycle::Completed
        && incoming.lifecycle == crate::WorkLifecycle::Completed
        && completion
            .as_ref()
            .zip(incoming.completion.as_ref())
            .is_some_and(|(before, after)| {
                completion_chosen
                    || (before.completed_at == after.completed_at
                        && before.actor == after.actor
                        && before.summary != after.summary)
            });
    let unsupported = changed_fields![
        external_ref => ExternalRef,
        evaluation_mode => EvaluationMode,
        kind => Kind,
        deferred_until => DeferredUntil,
        lifecycle => Lifecycle,
        parent_id => ParentId,
        child_requirement => ChildRequirement,
        superseded_by => SupersededBy,
        disposal_reason => DisposalReason,
        completion => Completion,
    ]
    .into_iter()
    .filter_map(|(field, changed)| {
        (changed
            && !(shared_completion_changed && field == TaskField::Completion)
            && !(reported_completion
                && matches!(field, TaskField::Lifecycle | TaskField::Completion))
            && !((reported_disposal || shared_disposal)
                && matches!(
                    field,
                    TaskField::Lifecycle | TaskField::SupersededBy | TaskField::DisposalReason
                )))
        .then_some(field)
    })
    .collect::<Vec<_>>();
    let scalar = ScalarChange {
        title: (*title != incoming.title).then(|| incoming.title.clone()),
        outcome: (*outcome != incoming.outcome).then(|| incoming.outcome.clone()),
        priority: (*priority != incoming.priority).then_some(incoming.priority),
        acceptance: (*acceptance != incoming.acceptance).then(|| incoming.acceptance.clone()),
        acceptance_bindings: (*acceptance != incoming.acceptance
            || *acceptance_bindings != incoming.acceptance_bindings)
            .then(|| incoming.acceptance_bindings.clone()),
        labels: (*labels != incoming.labels).then(|| incoming.labels.clone()),
        assigned_to: (*assigned_to != incoming.assigned_to).then(|| incoming.assigned_to.clone()),
    };
    let relations = compare_relations(held, incoming);
    let shared = *notes != incoming.notes
        || *decisions != incoming.decisions
        || *activity != incoming.activity
        || shared_completion_changed;
    if unsupported.is_empty()
        && scalar.is_empty()
        && relations.is_empty()
        && !reported_completion
        && !reported_disposal
        && !shared_disposal
        && !shared
    {
        return TaskDelta::Unchanged;
    }
    let scalar = (!scalar.is_empty()).then_some(scalar);
    TaskDelta::Changed(Box::new(TaskChange {
        scalar,
        relations,
        reported_completion,
        reported_disposal,
        shared_disposal,
        shared,
        unsupported,
    }))
}

fn compare_relations(held: &TaskDocument, incoming: &TaskDocument) -> RelationChange {
    let before = held
        .prerequisites
        .iter()
        .map(|id| id.0)
        .collect::<BTreeSet<_>>();
    let after = incoming
        .prerequisites
        .iter()
        .map(|id| id.0)
        .collect::<BTreeSet<_>>();
    let old_blockers = held
        .blockers
        .iter()
        .map(|blocker| (blocker.blocker_id.as_str(), blocker))
        .collect::<BTreeMap<_, _>>();
    let mut change = RelationChange {
        prerequisite_additions: after.difference(&before).copied().map(WorkId).collect(),
        prerequisite_removals: before.difference(&after).copied().map(WorkId).collect(),
        ..RelationChange::default()
    };
    let mut incoming_ids = HashSet::new();
    for blocker in &incoming.blockers {
        incoming_ids.insert(blocker.blocker_id.as_str());
        match old_blockers.get(blocker.blocker_id.as_str()) {
            Some(old) if *old != blocker => {
                change.blocker_rewrites.push(blocker.blocker_id.clone());
            }
            None => change.blocker_additions.push(blocker.clone()),
            Some(_) => {}
        }
    }
    for id in old_blockers.keys() {
        if !incoming_ids.contains(id) {
            change.blocker_removals.push((*id).to_owned());
        }
    }
    change
        .blocker_additions
        .sort_by(|left, right| left.blocker_id.cmp(&right.blocker_id));
    change.blocker_rewrites.sort();
    change
}

#[cfg(test)]
mod tests;

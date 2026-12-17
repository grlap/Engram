//! Monotonic shared information; none of these values grants local authority.

use super::{TaskDocument, activity::ActivityNotice};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Conflict {
    pub reason: &'static str,
    pub detail: String,
}

fn conflict(reason: &'static str, detail: impl Into<String>) -> Conflict {
    Conflict {
        reason,
        detail: detail.into(),
    }
}

/// One episode's immutable binding and monotonically advancing assertion.
/// A handoff may use one event to close an episode and start another, so event
/// identities are deliberately not required to be unique across episodes.
pub(crate) fn advance(before: &ActivityNotice, after: &ActivityNotice) -> Result<(), Conflict> {
    if before == after {
        return Ok(());
    }
    if before.activity_id != after.activity_id
        || before.task_id != after.task_id
        || before.origin_machine != after.origin_machine
        || before.actor != after.actor
    {
        return Err(conflict(
            "shared_identity",
            "activity identity or attribution differs",
        ));
    }
    if after.state_revision < before.state_revision {
        return Err(conflict(
            "activity_rollback",
            "activity revision moved backwards",
        ));
    }
    if after.state_revision == before.state_revision || after.event_id == before.event_id {
        return Err(conflict(
            "activity_conflict",
            "activity revision or transition identity conflicts",
        ));
    }
    Ok(())
}

fn retain_by_id<T, K, F>(
    before: &[T],
    after: &[T],
    id: F,
    missing_reason: &'static str,
    missing_detail: &'static str,
    changed_detail: &'static str,
) -> Result<(), Conflict>
where
    T: PartialEq,
    K: Ord,
    F: Fn(&T) -> &K,
{
    if before.is_empty() {
        return Ok(());
    }
    let sorted = before.windows(2).all(|pair| id(&pair[0]) < id(&pair[1]))
        && after.windows(2).all(|pair| id(&pair[0]) < id(&pair[1]));
    if sorted {
        let mut next_index = 0usize;
        for previous in before {
            let previous_id = id(previous);
            while next_index < after.len() && id(&after[next_index]) < previous_id {
                next_index += 1;
            }
            let Some(next) = after.get(next_index) else {
                return Err(conflict(missing_reason, missing_detail));
            };
            if id(next) != previous_id {
                return Err(conflict(missing_reason, missing_detail));
            }
            if next != previous {
                return Err(conflict("shared_identity", changed_detail));
            }
            next_index += 1;
        }
        return Ok(());
    }
    let incoming: std::collections::BTreeMap<&K, &T> =
        after.iter().map(|entry| (id(entry), entry)).collect();
    for previous in before {
        let Some(&next) = incoming.get(id(previous)) else {
            return Err(conflict(missing_reason, missing_detail));
        };
        if next != previous {
            return Err(conflict("shared_identity", changed_detail));
        }
    }
    Ok(())
}

/// Validate the retained subset. New entries pass their ordinary structural,
/// disclosure and store-wide ownership checks separately.
#[cfg(test)]
pub(crate) fn retains(before: &TaskDocument, after: &TaskDocument) -> Result<(), Conflict> {
    retains_members(&before.notes, &before.decisions, &before.activity, after)
}

/// Validate retained shared members without requiring a full predecessor
/// [`TaskDocument`].
pub(crate) fn retains_members(
    before_notes: &[super::notes::SharedNote],
    before_decisions: &[super::notes::SharedDecision],
    before_activity: &super::activity::ActivityMap,
    after: &TaskDocument,
) -> Result<(), Conflict> {
    retain_by_id(
        before_notes,
        &after.notes,
        |note| &note.id,
        "note_removal",
        "a retained shared note is missing",
        "a shared note's immutable content differs",
    )?;
    retain_by_id(
        before_decisions,
        &after.decisions,
        |decision| &decision.id,
        "decision_removal",
        "a retained shared decision is missing",
        "a shared decision's immutable content differs",
    )?;
    for (machine, entries) in before_activity {
        for (id, notice) in entries {
            let next = after
                .activity
                .get(machine)
                .and_then(|entries| entries.get(id))
                .ok_or_else(|| {
                    conflict("activity_removal", "a retained activity episode is missing")
                })?;
            advance(notice, next)?;
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static GOVERNING_EQUAL_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Governing equality compares only governing fields by reference, excluding
/// inert shared members (`notes`, `decisions`, `activity`) without cloning.
pub(crate) fn governing_equal(before: &TaskDocument, after: &TaskDocument) -> bool {
    #[cfg(test)]
    GOVERNING_EQUAL_CALLS.with(|count| count.set(count.get() + 1));
    let TaskDocument {
        id: before_id,
        external_ref: before_external_ref,
        title: before_title,
        outcome: before_outcome,
        acceptance: before_acceptance,
        acceptance_bindings: before_acceptance_bindings,
        evaluation_mode: before_evaluation_mode,
        kind: before_kind,
        priority: before_priority,
        labels: before_labels,
        assigned_to: before_assigned_to,
        deferred_until: before_deferred_until,
        lifecycle: before_lifecycle,
        parent_id: before_parent_id,
        child_requirement: before_child_requirement,
        prerequisites: before_prerequisites,
        blockers: before_blockers,
        superseded_by: before_superseded_by,
        disposal_reason: before_disposal_reason,
        completion: before_completion,
        notes: _,
        decisions: _,
        activity: _,
    } = before;
    let TaskDocument {
        id: after_id,
        external_ref: after_external_ref,
        title: after_title,
        outcome: after_outcome,
        acceptance: after_acceptance,
        acceptance_bindings: after_acceptance_bindings,
        evaluation_mode: after_evaluation_mode,
        kind: after_kind,
        priority: after_priority,
        labels: after_labels,
        assigned_to: after_assigned_to,
        deferred_until: after_deferred_until,
        lifecycle: after_lifecycle,
        parent_id: after_parent_id,
        child_requirement: after_child_requirement,
        prerequisites: after_prerequisites,
        blockers: after_blockers,
        superseded_by: after_superseded_by,
        disposal_reason: after_disposal_reason,
        completion: after_completion,
        notes: _,
        decisions: _,
        activity: _,
    } = after;
    before_id == after_id
        && before_external_ref == after_external_ref
        && before_title == after_title
        && before_outcome == after_outcome
        && before_acceptance == after_acceptance
        && before_acceptance_bindings == after_acceptance_bindings
        && before_evaluation_mode == after_evaluation_mode
        && before_kind == after_kind
        && before_priority == after_priority
        && before_labels == after_labels
        && before_assigned_to == after_assigned_to
        && before_deferred_until == after_deferred_until
        && before_lifecycle == after_lifecycle
        && before_parent_id == after_parent_id
        && before_child_requirement == after_child_requirement
        && before_prerequisites == after_prerequisites
        && before_blockers == after_blockers
        && before_superseded_by == after_superseded_by
        && before_disposal_reason == after_disposal_reason
        && before_completion == after_completion
}

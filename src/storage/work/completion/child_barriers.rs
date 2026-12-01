//! Validates the required-child completion barriers of a `CompletionSeal`
//! (child seals, restored-child completions, waivers, and successor
//! resolutions) and the ancestor / root-execution admission checks that gate
//! whether a work item may execute, reopen, or complete.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::{
    ChildRequirement, CompletionSeal, FeedId, ObjectId, RequiredChildWaiver, RestoredRecord,
    RootExecution, RootExecutionId, SCHEMA_VERSION, StoreError, WorkClaimState, WorkEvent,
    WorkHandoffState, WorkId, WorkItem, WorkLifecycle, WorkRun, WorkTransition,
    active_root_execution_optional, feed_parts, load_handoff_offer_projection,
    load_typed_work_object, load_work_claim_optional, load_work_item, load_work_run, parse_work_id,
    validate_completion_seal_environment_basis_on, validate_completion_seal_obligation_basis_on,
    validate_completion_seal_obligation_basis_with_filter_on, validate_stored_seal_root,
    work_completed_by_restored_record_on,
};

pub(in crate::storage::work) fn validate_completion_seal_children_on(
    connection: &Connection,
    seal: &CompletionSeal,
    depth: usize,
) -> Result<(), StoreError> {
    let mut verified_children = HashMap::new();
    validate_completion_seal_children_with_cache_on(
        connection,
        seal,
        depth,
        &mut verified_children,
        None,
    )
    .map(|_| ())
}

/// Validates required-child barriers and returns the subtree height (in child
/// edges below `seal`), memoizing validated child seals by `(seal_id ->
/// subtree_height)` so reusing a previously validated seal still enforces the
/// exact `depth + 1 + child_height <= 1_024` corruption guard regardless of
/// iteration order.
pub(in crate::storage::work) fn validate_completion_seal_children_with_cache_on(
    connection: &Connection,
    seal: &CompletionSeal,
    depth: usize,
    verified_children: &mut HashMap<ObjectId, usize>,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<usize, StoreError> {
    if depth > 1_024 {
        return Err(StoreError::InvalidWorkProjection(
            "completion-seal child graph exceeds the corruption guard".into(),
        ));
    }
    let mut seen = HashSet::new();
    let mut seen_children = HashSet::new();
    let mut transitively_restored = false;
    let mut max_subtree_height = 0_usize;
    for child_hash in &seal.required_child_seals {
        if !seen.insert(child_hash.clone()) {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completion seal for run {} repeats child seal {child_hash}",
                seal.run_id.0
            )));
        }
        let child_seal: CompletionSeal =
            load_typed_work_object(connection, child_hash, "completion_seal")?;
        validate_stored_seal_root(connection, &child_seal, child_hash)?;
        let child = load_work_item(connection, child_seal.work_id)?;
        if !seen_children.insert(child.work_id) {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completion seal for run {} repeats child work {:?}",
                seal.run_id.0, child.work_id
            )));
        }
        if child.parent_id != Some(seal.work_id)
            || child.child_requirement != ChildRequirement::Required
            || child_seal.root_id != seal.root_id
            || child_seal.root_execution_id != seal.root_execution_id
        {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completion seal for run {} cites unrelated child seal {child_hash}",
                seal.run_id.0
            )));
        }
        let child_height = if let Some(&cached_height) = verified_children.get(child_hash) {
            if depth.saturating_add(1).saturating_add(cached_height) > 1_024 {
                return Err(StoreError::InvalidWorkProjection(
                    "completion-seal child graph exceeds the corruption guard".into(),
                ));
            }
            cached_height
        } else {
            validate_completion_seal_obligation_basis_with_filter_on(
                connection,
                &child_seal,
                source_changed,
            )?;
            validate_completion_seal_environment_basis_on(connection, &child_seal)?;
            let height = validate_completion_seal_children_with_cache_on(
                connection,
                &child_seal,
                depth + 1,
                verified_children,
                source_changed,
            )?;
            verified_children.insert(child_hash.clone(), height);
            height
        };
        max_subtree_height = max_subtree_height.max(child_height.saturating_add(1));
        transitively_restored |= child_seal.restored;
    }
    for record_id in &seal.restored_child_completions {
        if !seen.insert(record_id.clone()) {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completion seal for run {} repeats restored child record {record_id}",
                seal.run_id.0
            )));
        }
        let child = validate_restored_child_completion_on(connection, seal, record_id)?;
        if !seen_children.insert(child) {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completion seal for run {} cites unrelated restored child record {record_id}",
                seal.run_id.0
            )));
        }
        transitively_restored = true;
    }
    super::child_resolutions::validate_resolutions_on(connection, seal, &mut seen_children)?;
    if seal.restored != transitively_restored {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} has an invalid restored marker",
            seal.run_id.0
        )));
    }
    Ok(max_subtree_height)
}

/// A sealed citation names a historical record, even after the child reopens
/// or receives another report. Live selection below still requires the latest
/// currently completed child; auditing an old seal must retain its original cut.
fn validate_restored_child_completion_on(
    connection: &Connection,
    seal: &CompletionSeal,
    record_id: &ObjectId,
) -> Result<WorkId, StoreError> {
    let record: RestoredRecord =
        load_typed_work_object(connection, record_id, "work_restored_record")?;
    let parent: WorkItem = load_typed_work_object(
        connection,
        &seal.accepted_work_revision_hash,
        "work_item_revision",
    )?;
    let projected: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_restored_records
         WHERE work_id = ?1 AND generation_index = ?2 AND record_id = ?3)",
        params![
            record.work_id.0.to_string(),
            i64::try_from(record.generation_index).ok(),
            record_id.as_str()
        ],
        |row| row.get(0),
    )?;
    if !projected
        || record.schema_version != crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
        || record.work_id != record.item.work_id
        || record.project_id != parent.project_id
        || parent.work_id != seal.work_id
        || parent.root_id != seal.root_id
        || parent.revision != seal.accepted_work_revision
        || record.history.completion.is_none()
        || record.item.parent_id != Some(seal.work_id)
        || record.item.root_id != seal.root_id
        || record.item.child_requirement != ChildRequirement::Required
        || record.item.lifecycle != WorkLifecycle::Completed
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} cites unrelated restored child record {record_id}",
            seal.run_id.0
        )));
    }
    Ok(record.work_id)
}

pub(super) fn required_restored_child_completions(
    connection: &Connection,
    parent_id: WorkId,
) -> Result<Vec<ObjectId>, StoreError> {
    let child_ids = connection
        .prepare(
            "SELECT child.work_id FROM work_items child
             WHERE child.parent_id = ?1
               AND child.child_requirement = 'required'
               AND child.lifecycle = 'completed'
             ORDER BY child.work_id",
        )?
        .query_map([parent_id.0.to_string()], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut records = Vec::with_capacity(child_ids.len());
    for child_id in child_ids {
        let child_id = parse_work_id(&child_id)?;
        let child = load_work_item(connection, child_id)?;
        if !work_completed_by_restored_record_on(connection, &child)? {
            continue;
        }
        let Some((hash, record)) =
            super::super::query::latest_restored_record(connection, child_id)?
        else {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completed restored child {child_id:?} has no restored completion record"
            )));
        };
        if record.history.completion.is_none() {
            return Err(StoreError::InvalidWorkProjection(format!(
                "completed restored child {child_id:?} has no completion proof"
            )));
        }
        records.push(hash);
    }
    Ok(records)
}

pub(super) fn required_child_seals(
    connection: &Connection,
    parent_id: WorkId,
    root_execution_id: RootExecutionId,
) -> Result<Vec<ObjectId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT child.work_id, run.run_id, seals.seal_id
         FROM work_items child
         JOIN work_runs run ON run.work_id = child.work_id
         JOIN work_completion_seals seals ON seals.run_id = run.run_id
         WHERE child.parent_id = ?1
           AND run.root_execution_id = ?2
           AND child.child_requirement = 'required'
           AND child.lifecycle = 'completed'
           AND run.state = 'completed'
           AND run.generation = (
               SELECT MAX(latest.generation) FROM work_runs latest
               WHERE latest.work_id = child.work_id
           )
         ORDER BY child.work_id",
    )?;
    let rows = statement
        .query_map(
            params![parent_id.0.to_string(), root_execution_id.0.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let mut hashes = Vec::with_capacity(rows.len());
    for (child_work, child_run, stored_hash) in rows {
        let hash = ObjectId::from_stored(stored_hash.clone())
            .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
        let seal: CompletionSeal = load_typed_work_object(connection, &hash, "completion_seal")?;
        validate_stored_seal_root(connection, &seal, &hash)?;
        if seal.work_id.0.to_string() != child_work
            || seal.run_id.0.to_string() != child_run
            || seal.root_execution_id != root_execution_id
        {
            return Err(StoreError::InvalidWorkProjection(format!(
                "required child seal {hash} does not match its child run"
            )));
        }
        validate_completion_seal_obligation_basis_on(connection, &seal)?;
        validate_completion_seal_environment_basis_on(connection, &seal)?;
        validate_completion_seal_children_on(connection, &seal, 0)?;
        hashes.push(hash);
    }
    Ok(hashes)
}

pub(in crate::storage::work) fn validated_required_child_waivers(
    connection: &Connection,
    parent_id: WorkId,
    execution: &RootExecution,
) -> Result<Vec<RequiredChildWaiver>, StoreError> {
    required_child_waivers_on(connection, parent_id, execution, WaiverValidation::Live)
}

#[derive(Clone, Copy)]
enum WaiverValidation<'a> {
    Live,
    Audit(&'a super::super::root_state::History),
}

fn required_child_waivers_on(
    connection: &Connection,
    parent_id: WorkId,
    execution: &RootExecution,
    validation: WaiverValidation<'_>,
) -> Result<Vec<RequiredChildWaiver>, StoreError> {
    // The root-execution projection is already bound to the latest canonical
    // event. An empty projected waiver set cannot authorize completion, so it
    // is safe to avoid replaying the retained root history here. Doctor still
    // compares nonempty projected sets with the replayed history below.
    if execution.required_child_waivers.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT object_id FROM work_feed_entries
         WHERE feed_kind = 'root_work' AND feed_id = ?1
           AND object_kind = 'work_event'
         ORDER BY position",
    )?;
    let hashes = statement
        .query_map([execution.root_id.0.to_string()], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    let mut events = HashMap::new();
    let mut witnesses = Vec::new();
    for stored_hash in hashes {
        let hash = ObjectId::from_stored(stored_hash.clone())
            .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
        let event: WorkEvent = load_typed_work_object(connection, &hash, "work_event")?;
        let Some(event_execution) = event.root_execution.as_ref() else {
            continue;
        };
        if event_execution.root_execution_id != execution.root_execution_id {
            continue;
        }
        // Live completion needs only this parent's barriers. The full audit
        // checks the complete generation, including other parents.
        if matches!(validation, WaiverValidation::Live) && event.work_id != parent_id {
            continue;
        }
        let WorkTransition::RequiredChildWaived {
            child_id,
            child_revision,
            reason,
        } = &event.transition
        else {
            continue;
        };
        let child = load_work_item(connection, *child_id)?;
        let waiver = RequiredChildWaiver {
            work_id: *child_id,
            work_revision: *child_revision,
            waived_by: event.actor.actor_id.clone(),
            reason: reason.clone(),
        };
        let event_contains_exact_waiver = match validation {
            WaiverValidation::Audit(history) => {
                history.child_waiver_at(event_execution, *child_id) == Some(&waiver)
            }
            WaiverValidation::Live => {
                witnesses.push((event_execution.clone(), waiver.clone()));
                true // The shared fact/ancestry proof below must succeed.
            }
        };
        let valid = event.schema_version == SCHEMA_VERSION
            && event.project_id == execution.project_id
            && event.root_id == execution.root_id
            && event.work_id == child.parent_id.unwrap_or(event.work_id)
            && child.parent_id == Some(event.work_id)
            && child.root_id == execution.root_id
            && child.child_requirement == ChildRequirement::Required
            && matches!(
                child.lifecycle,
                WorkLifecycle::Cancelled | WorkLifecycle::Superseded
            )
            && child.revision == *child_revision
            && event_contains_exact_waiver;
        if !valid || events.insert(*child_id, waiver).is_some() {
            return Err(StoreError::InvalidWorkProjection(format!(
                "required-child waiver event {hash} is not uniquely bound"
            )));
        }
    }

    let mut projected = HashMap::new();
    for waiver in &execution.required_child_waivers {
        if matches!(validation, WaiverValidation::Live)
            && load_work_item(connection, waiver.work_id)?.parent_id != Some(parent_id)
        {
            continue;
        }
        if projected.insert(waiver.work_id, waiver.clone()).is_some() {
            return Err(StoreError::InvalidWorkProjection(format!(
                "root execution {:?} duplicates a required-child waiver for {:?}",
                execution.root_execution_id, waiver.work_id
            )));
        }
    }
    if projected != events {
        return Err(StoreError::InvalidWorkProjection(format!(
            "root execution {:?} required-child waivers do not match canonical events",
            execution.root_execution_id
        )));
    }
    if matches!(validation, WaiverValidation::Live) {
        super::super::root_state::verify_waiver_witnesses(connection, execution, &witnesses)?;
    }

    let mut direct = Vec::new();
    for waiver in projected.into_values() {
        let child = load_work_item(connection, waiver.work_id)?;
        if child.parent_id == Some(parent_id) {
            direct.push(waiver);
        }
    }
    direct.sort_by(super::super::root_state::compare_child_waivers);
    Ok(direct)
}

pub(super) fn verify_required_child_waiver_bindings(
    connection: &Connection,
    audit: &mut super::super::root_state::Audit,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut statement = connection.prepare(
        "SELECT root_execution_id
         FROM work_root_executions ORDER BY root_execution_id",
    )?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for root_execution_id in rows {
        *checked += 1;
        let valid = super::super::query::parse_root_execution_id(&root_execution_id)
            .and_then(|id| super::super::root_state::projected(connection, id))
            .is_ok_and(|(execution, address)| {
                // An empty projected set needs no history, as the validator
                // itself decides; do not replay a generation for it.
                execution.required_child_waivers.is_empty()
                    || audit.history(connection, &address).is_some_and(|history| {
                        required_child_waivers_on(
                            connection,
                            execution.root_id,
                            &execution,
                            WaiverValidation::Audit(history),
                        )
                        .is_ok()
                    })
            });
        if !valid {
            invalid.push(format!(
                "work_root_execution:{root_execution_id}:invalid_required_child_waivers"
            ));
        }
    }
    Ok(())
}

pub(super) fn unfinished_optional_children(
    connection: &Connection,
    parent_id: WorkId,
) -> Result<Vec<WorkId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT work_id FROM work_items
         WHERE parent_id = ?1 AND child_requirement = 'optional'
           AND lifecycle != 'completed'
         ORDER BY work_id",
    )?;
    statement
        .query_map([parent_id.0.to_string()], |row| row.get::<_, String>(0))?
        .map(|row| parse_work_id(&row?))
        .collect()
}

pub(in crate::storage::work) fn live_descendant_execution_authority(
    connection: &Connection,
    root_id: WorkId,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let descendant_ids = {
        let mut statement = connection.prepare(
            "WITH RECURSIVE descendants(work_id) AS (
                 SELECT work_id FROM work_items WHERE parent_id = ?1
                 UNION
                 SELECT child.work_id FROM work_items child
                 JOIN descendants parent ON child.parent_id = parent.work_id
             )
             SELECT work_id FROM descendants ORDER BY work_id",
        )?;
        statement
            .query_map([root_id.0.to_string()], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for stored_id in descendant_ids {
        let item = load_work_item(connection, parse_work_id(&stored_id)?)?;
        let Some(run_id) = item.active_run_id else {
            continue;
        };
        let run = load_work_run(connection, run_id)?;
        if run.work_id != item.work_id {
            return Err(StoreError::InvalidWorkProjection(format!(
                "active run {run_id:?} belongs to a different work item"
            )));
        }
        if load_work_claim_optional(connection, run_id)?
            .is_some_and(|claim| claim.state == WorkClaimState::Active && claim.expires_at > now)
        {
            return Ok(true);
        }
        let offers = {
            let mut statement = connection.prepare(
                "SELECT offer_object_id, offer_json FROM work_handoff_offers
                 WHERE run_id = ?1 ORDER BY offer_id",
            )?;
            statement
                .query_map([run_id.0.to_string()], |row| {
                    Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        for row in offers {
            let offer = load_handoff_offer_projection(connection, row)?;
            if offer.state == WorkHandoffState::Offered && offer.expires_at > now {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(in crate::storage::work) struct AncestorExecutionState {
    pub project_id: crate::domain::ProjectId,
    pub root_id: WorkId,
    pub parent_id: Option<WorkId>,
    pub ancestor: crate::domain::WorkBlockingAncestor,
}

pub(in crate::storage::work) fn first_blocking_ancestor(
    item: &WorkItem,
    mut load: impl FnMut(WorkId) -> Result<AncestorExecutionState, StoreError>,
) -> Result<Option<crate::domain::WorkBlockingAncestor>, StoreError> {
    let mut parent_id = item.parent_id;
    let mut visited = HashSet::new();
    let mut reached_root = item.work_id == item.root_id;
    while let Some(parent) = parent_id {
        if visited.contains(&parent) || visited.len() >= 1_024 {
            return Err(StoreError::InvalidWorkProjection(
                "work hierarchy is cyclic or exceeds the corruption guard".into(),
            ));
        }
        let state = load(parent)?;
        // The reader charges this traversal entry before its set allocation.
        visited.insert(parent);
        if state.project_id != item.project_id || state.root_id != item.root_id {
            return Err(StoreError::InvalidWorkProjection(format!(
                "work ancestor {:?} crosses its project or root boundary",
                state.ancestor.work_id
            )));
        }
        if state.ancestor.lifecycle != WorkLifecycle::Open {
            return Ok(Some(state.ancestor));
        }
        reached_root |= state.ancestor.work_id == item.root_id;
        parent_id = state.parent_id;
    }
    if !reached_root {
        return Err(StoreError::InvalidWorkProjection(format!(
            "work {:?} does not reach its declared root {:?}",
            item.work_id, item.root_id
        )));
    }
    Ok(None)
}

pub(in crate::storage::work) fn blocking_ancestor_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<crate::domain::WorkBlockingAncestor>, StoreError> {
    first_blocking_ancestor(item, |parent| {
        let ancestor = load_work_item(connection, parent)?;
        Ok(AncestorExecutionState {
            project_id: ancestor.project_id,
            root_id: ancestor.root_id,
            parent_id: ancestor.parent_id,
            ancestor: crate::domain::WorkBlockingAncestor {
                work_id: ancestor.work_id,
                short_ref: ancestor.short_ref,
                lifecycle: ancestor.lifecycle,
            },
        })
    })
}

pub(in crate::storage::work) fn ancestors_admit_execution(
    connection: &Connection,
    item: &WorkItem,
) -> Result<bool, StoreError> {
    Ok(blocking_ancestor_on(connection, item)?.is_none())
}

pub(in crate::storage::work) fn work_run_uses_active_root_execution(
    connection: &Connection,
    item: &WorkItem,
) -> Result<bool, StoreError> {
    let run_id = item.active_run_id.ok_or_else(|| {
        StoreError::InvalidWorkProjection(format!("open work {:?} has no active run", item.work_id))
    })?;
    let run = load_work_run(connection, run_id)?;
    run_uses_active_root_execution(connection, item, &run)
}

pub(in crate::storage::work) fn run_uses_active_root_execution(
    connection: &Connection,
    item: &WorkItem,
    run: &WorkRun,
) -> Result<bool, StoreError> {
    run_uses_active_root_execution_in_scope(connection, item, run, None)
}

pub(in crate::storage::work) fn run_uses_active_root_execution_in_scope(
    connection: &Connection,
    item: &WorkItem,
    run: &WorkRun,
    scope: Option<&super::super::RootReadScope<'_>>,
) -> Result<bool, StoreError> {
    if let Some(scope) = scope {
        scope.check_connection(connection)?;
    }
    if run.work_id != item.work_id {
        return Err(StoreError::InvalidWorkProjection(format!(
            "run {:?} does not belong to work {:?}",
            run.run_id, item.work_id
        )));
    }
    let execution = match scope {
        Some(scope) => scope.active_optional(item.root_id)?,
        None => active_root_execution_optional(connection, item.root_id)?.map(std::rc::Rc::new),
    };
    let Some(execution) = execution else {
        return Ok(false);
    };
    if execution.project_id != item.project_id || execution.root_id != item.root_id {
        return Err(StoreError::InvalidWorkProjection(format!(
            "root execution {:?} crosses the work project or root boundary",
            execution.root_execution_id
        )));
    }
    Ok(execution.root_execution_id == run.root_execution_id)
}

pub(in crate::storage::work) fn feed_head(
    connection: &Connection,
    feed: &FeedId,
) -> Result<i64, StoreError> {
    let (feed_kind, feed_id) = feed_parts(feed);
    Ok(connection
        .query_row(
            "SELECT position FROM work_feed_heads WHERE feed_kind = ?1 AND feed_id = ?2",
            params![feed_kind, feed_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

pub(super) fn refuse_completed_ancestor(
    connection: &Connection,
    item: &WorkItem,
) -> Result<(), StoreError> {
    let mut parent_id = item.parent_id;
    let mut depth = 0_u16;
    while let Some(parent) = parent_id {
        depth += 1;
        if depth > 1_024 {
            return Err(StoreError::InvalidWorkProjection(
                "work hierarchy depth exceeds the corruption guard".into(),
            ));
        }
        let ancestor = load_work_item(connection, parent)?;
        if ancestor.lifecycle == WorkLifecycle::Completed {
            return Err(StoreError::InvalidWork(format!(
                "cannot reopen child work while completed ancestor {:?} consumes its seal",
                ancestor.work_id
            )));
        }
        parent_id = ancestor.parent_id;
    }
    Ok(())
}

pub(in crate::storage::work) fn work_is_ancestor_of(
    connection: &Connection,
    candidate: WorkId,
    descendant: &WorkItem,
) -> Result<bool, StoreError> {
    let mut parent_id = descendant.parent_id;
    let mut depth = 0_u16;
    while let Some(parent) = parent_id {
        depth += 1;
        if depth > 1_024 {
            return Err(StoreError::InvalidWorkProjection(
                "work hierarchy depth exceeds the corruption guard".into(),
            ));
        }
        let ancestor = load_work_item(connection, parent)?;
        if ancestor.project_id != descendant.project_id || ancestor.root_id != descendant.root_id {
            return Err(StoreError::InvalidWorkProjection(format!(
                "work ancestor {:?} crosses its project or root boundary",
                ancestor.work_id
            )));
        }
        if ancestor.work_id == candidate {
            return Ok(true);
        }
        parent_id = ancestor.parent_id;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DevelopmentNoopRedactor;
    use crate::domain::{DecomposeWorkRequest, WorkPlanningAuthority};
    use crate::storage::SqliteStore;
    use crate::storage::work::test_support::{
        actor, at, checkpoint, child as child_draft, claim, completion_request, evidence,
        root_request,
    };

    #[test]
    fn memoized_child_height_enforces_depth_limit_regardless_of_visit_order() {
        let mut store = SqliteStore::open_in_memory().expect("open in-memory store");
        let parent = store
            .create_work(
                &root_request("child-barrier-height", "parent", 0),
                &DevelopmentNoopRedactor,
            )
            .expect("create parent");
        let parent_claim = claim(&mut store, &parent, "holder", "claim-parent", 1, 3600);
        let decomposition = store
            .decompose_work(
                &DecomposeWorkRequest {
                    parent_id: parent.work_id,
                    expected_parent_revision: parent.revision,
                    children: vec![child_draft("child", ChildRequirement::Required, "child")],
                    prerequisites: Vec::new(),
                    authority: WorkPlanningAuthority::Claim {
                        run_id: parent_claim.run_id,
                        holder: parent_claim.holder.clone(),
                        claim_id: parent_claim.claim_id,
                        claim_fence: parent_claim.fence,
                    },
                    actor: actor("holder"),
                    idempotency_key: "decompose-child".into(),
                    created_at: at(2),
                },
                &DevelopmentNoopRedactor,
            )
            .expect("decompose child");
        let parent = decomposition.parent;
        let child = decomposition.children[0].clone();
        let child_claim = claim(&mut store, &child, "holder", "claim-child", 3, 3600);
        let child_proof = evidence(&mut store, &child, &child_claim, "holder", "child-ev", 4);
        checkpoint(
            &mut store,
            &child,
            &child_claim,
            "holder",
            "child-cp",
            5,
            std::slice::from_ref(&child_proof),
        );
        store
            .complete_work(
                &completion_request(
                    &child,
                    &child_claim,
                    "holder",
                    &child_proof,
                    "child-done",
                    6,
                ),
                &DevelopmentNoopRedactor,
            )
            .expect("complete child");
        let parent_proof = evidence(&mut store, &parent, &parent_claim, "holder", "parent-ev", 7);
        checkpoint(
            &mut store,
            &parent,
            &parent_claim,
            "holder",
            "parent-cp",
            8,
            std::slice::from_ref(&parent_proof),
        );
        let parent_seal = store
            .complete_work(
                &completion_request(
                    &parent,
                    &parent_claim,
                    "holder",
                    &parent_proof,
                    "parent-done",
                    9,
                ),
                &DevelopmentNoopRedactor,
            )
            .expect("complete parent");
        let child_seal_id = parent_seal.required_child_seals[0].clone();

        let mut cached = HashMap::from([(child_seal_id, 1_020_usize)]);
        let ok_height = validate_completion_seal_children_with_cache_on(
            &store.connection,
            &parent_seal,
            3,
            &mut cached,
            None,
        )
        .expect("depth 3 + 1 + cached_height 1020 == 1024 must succeed");
        assert_eq!(ok_height, 1_021);

        let err = validate_completion_seal_children_with_cache_on(
            &store.connection,
            &parent_seal,
            4,
            &mut cached,
            None,
        )
        .expect_err("depth 4 + 1 + cached_height 1020 == 1025 must trip guard");
        assert!(
            err.to_string()
                .contains("completion-seal child graph exceeds the corruption guard"),
            "unexpected error: {err}"
        );
    }
}

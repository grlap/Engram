//! Sparse rebuildable projections for bounded task-sync activity and shareable native note reads.
//!
//! Both tables contain only narrow keys derived transactionally from existing durable rows
//! (never duplicating note bodies or widening durable schema). Both are registered in
//! `REBUILDABLE_WORK_SCHEMA_OBJECTS`, verified by `verify_all`, and rebuilt from durable rows
//! by `engram doctor --repair-projections`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::super::StoreError;
use super::task_sync::activity::{
    PendingSuccessor, matches_pending_successor, operator_acquisition, successor_action,
};
use crate::{
    ActorContext, CanonicalObject, CompletionSeal, ObjectId, ProjectId, RestoredWorkEvidence,
    WorkCheckpoint, WorkClaim, WorkEvent, WorkEvidence, WorkId, WorkTransition,
    domain::WorkObservation,
};

pub(super) const CREATE_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS work_activity_events (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             position INTEGER NOT NULL CHECK(position > 0),
             event_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             pending_transfer_json BLOB,
             shareable INTEGER NOT NULL DEFAULT 1 CHECK(shareable IN (0, 1)),
             episode_shareable INTEGER NOT NULL DEFAULT 0 CHECK(episode_shareable IN (0, 1)),
             PRIMARY KEY(work_id, position)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_activity_events_shareable
             ON work_activity_events(work_id, position)
             WHERE shareable = 1;
         CREATE TABLE IF NOT EXISTS work_activity_excluded_counts (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             reason TEXT NOT NULL,
             count INTEGER NOT NULL CHECK(count > 0),
             PRIMARY KEY(work_id, reason)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_shareable_native_notes (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             note_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             withdrawn INTEGER NOT NULL DEFAULT 0 CHECK(withdrawn IN (0, 1)),
             family TEXT NOT NULL CHECK(family IN ('run', 'restored', 'observation')),
             object_kind TEXT NOT NULL CHECK(object_kind IN ('work_evidence', 'work_restored_evidence', 'work_observation')),
             PRIMARY KEY(work_id, withdrawn, note_id)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_note_excluded_counts (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             category TEXT NOT NULL CHECK(category IN ('fixed', 'note')),
             reason TEXT NOT NULL,
             count INTEGER NOT NULL CHECK(count > 0),
             PRIMARY KEY(work_id, category, reason)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_completion_supersession_members (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             member_id TEXT NOT NULL,
             completion_position INTEGER NOT NULL CHECK(completion_position > 0),
             completion_event_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             seal_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             checkpoint_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             reopen_position INTEGER CHECK(reopen_position IS NULL OR reopen_position > completion_position),
             PRIMARY KEY(project_id, work_id, member_id, completion_position)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_completion_supersession_members_open
             ON work_completion_supersession_members(project_id, work_id)
             WHERE reopen_position IS NULL;";

pub(super) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(CREATE_SCHEMA_SQL)?;
    Ok(())
}

/// Whether `transition` is a local activity/disposal boundary event that must
/// be indexed in `work_activity_events`.
pub(super) fn is_activity_boundary(transition: &WorkTransition) -> bool {
    matches!(
        transition,
        WorkTransition::Claimed { .. }
            | WorkTransition::HandedOff { .. }
            | WorkTransition::Released { .. }
            | WorkTransition::Completed { .. }
            | WorkTransition::CompletionReported { .. }
            | WorkTransition::Disposed { .. }
            | WorkTransition::SupersededByImport { .. }
    )
}

/// Static exclusion classification over immutable canonical note fields only.
/// Returns `None` when the note is statically shareable, `Some(("fixed", reason))`
/// for kind-level exclusions (`gate`) that take precedence over task restriction,
/// or `Some(("note", reason))` for content/actor exclusions that map to
/// `"restricted task"` when the task is restricted.
pub(super) fn static_note_exclusion(
    has_gate: bool,
    refs: &[String],
    summary: &str,
    actor: &ActorContext,
) -> Option<(&'static str, &'static str)> {
    if has_gate {
        return Some(("fixed", "gate"));
    }
    if !refs.is_empty() {
        return Some(("note", "references"));
    }
    if let Some(reason) = crate::task_sync::notes::prose_exclusion(summary) {
        return Some(("note", reason));
    }
    if let Some(reason) = crate::task_sync::notes::author_exclusion(&actor.actor_id) {
        return Some(("note", reason));
    }
    if let Some(reason) = crate::task_sync::notes::author_exclusion(&actor.actor_kind) {
        return Some(("note", reason));
    }
    None
}

/// Static shareability predicate over immutable canonical activity actor fields.
fn is_activity_actor_shareable(actor: &ActorContext) -> bool {
    activity_actor_exclusion_reason(actor).is_none()
}

fn activity_actor_exclusion_reason(actor: &ActorContext) -> Option<&'static str> {
    crate::task_sync::notes::author_exclusion(&actor.actor_id)
        .or_else(|| crate::task_sync::notes::author_exclusion(&actor.actor_kind))
}

/// Returns the static actor-exclusion reason for EVERY native activity episode
/// start whose actor is excluded, including a `HandedOff` successor whose event
/// row stays in `shareable = 1` so replay can close the shareable predecessor.
/// Projection-backed capture (`activity::capture_from_projection_inner`) skips
/// re-inserting unretained author-excluded native episodes during replay so
/// both replay and clean-baseline paths report identical exact omission counts
/// from `work_activity_excluded_counts` without double-counting.
fn excluded_activity_start_reason(
    event: &WorkEvent,
    is_boundary: bool,
    started_successor: bool,
) -> Option<&'static str> {
    if started_successor {
        return activity_actor_exclusion_reason(&event.actor);
    }
    if !is_boundary {
        return None;
    }
    match &event.transition {
        WorkTransition::Claimed { .. } if !operator_acquisition(event) => {
            activity_actor_exclusion_reason(&event.actor)
        }
        WorkTransition::HandedOff { .. } => activity_actor_exclusion_reason(&event.actor),
        _ => None,
    }
}

fn increment_excluded_activity_count_on(
    connection: &Connection,
    work_id_str: &str,
    reason: &str,
) -> Result<(), StoreError> {
    let mut stmt = connection.prepare_cached(
        "INSERT INTO work_activity_excluded_counts (work_id, reason, count)
         VALUES (?1, ?2, 1)
         ON CONFLICT(work_id, reason) DO UPDATE SET count = count + 1",
    )?;
    stmt.execute(params![work_id_str, reason])?;
    Ok(())
}

/// Computes `(row_shareable, next_episode_shareable, promote_prev_operator_row)`
/// for one indexed activity event, shared identically by transactional append,
/// projection rebuild, and doctor verification.
fn classify_activity_shareability(
    event: &WorkEvent,
    is_boundary: bool,
    started_successor: bool,
    prev_episode_shareable: bool,
) -> (bool, bool, bool) {
    if started_successor {
        let actor_shareable = is_activity_actor_shareable(&event.actor);
        return (actor_shareable, actor_shareable, actor_shareable);
    }
    debug_assert!(is_boundary);
    match &event.transition {
        WorkTransition::Claimed { .. } if operator_acquisition(event) => (false, false, false),
        WorkTransition::Claimed { .. } => {
            let actor_shareable = is_activity_actor_shareable(&event.actor);
            (actor_shareable, actor_shareable, false)
        }
        WorkTransition::HandedOff { .. } => {
            let actor_shareable = is_activity_actor_shareable(&event.actor);
            (
                prev_episode_shareable || actor_shareable,
                actor_shareable,
                false,
            )
        }
        WorkTransition::Released { .. }
        | WorkTransition::Completed { .. }
        | WorkTransition::CompletionReported { .. }
        | WorkTransition::Disposed { .. }
        | WorkTransition::SupersededByImport { .. } => (prev_episode_shareable, false, false),
        _ => (false, prev_episode_shareable, false),
    }
}

/// Maintains `work_activity_events` and `work_completion_supersession_members`
/// transactionally on local `work_event` append with O(1) cost and no per-write
/// history replay. Returns `true` when this event starts or promotes a shareable
/// (`shareable = 1`) activity episode.
pub(super) fn record_work_event_on(
    connection: &Connection,
    event_id: &ObjectId,
    event: &WorkEvent,
    project_position: i64,
) -> Result<bool, StoreError> {
    let work_id_str = event.work_id.0.to_string();
    match &event.transition {
        WorkTransition::Completed { seal } => {
            record_completion_supersession_members_on(
                connection,
                &event.project_id.0,
                &work_id_str,
                event.work_id,
                event.created_at,
                project_position,
                event_id,
                seal,
            )?;
        }
        WorkTransition::Reopened { .. } => {
            let mut close_stmt = connection.prepare_cached(
                "UPDATE work_completion_supersession_members
                 SET reopen_position = ?3
                 WHERE project_id = ?1 AND work_id = ?2
                   AND reopen_position IS NULL
                   AND completion_position < ?3",
            )?;
            close_stmt.execute(params![
                event.project_id.0.as_str(),
                work_id_str.as_str(),
                project_position,
            ])?;
        }
        _ => {}
    }
    let is_boundary = is_activity_boundary(&event.transition);
    if !is_boundary && !successor_action(&event.transition) {
        return Ok(false);
    }
    let mut latest_stmt = connection.prepare_cached(
        "SELECT position, pending_transfer_json, episode_shareable
         FROM work_activity_events
         WHERE work_id = ?1
         ORDER BY position DESC
         LIMIT 1",
    )?;
    let latest: Option<(i64, Option<Vec<u8>>, i64)> = latest_stmt
        .query_row([work_id_str.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let prev_episode_shareable = latest.as_ref().is_some_and(|(_, _, flag)| *flag != 0);
    if is_boundary {
        let pending_json = match &event.transition {
            WorkTransition::Claimed { claim, .. } if operator_acquisition(event) => {
                Some(serde_json::to_vec(claim)?)
            }
            _ => None,
        };
        let (shareable, next_episode_shareable, _) =
            classify_activity_shareability(event, true, false, prev_episode_shareable);
        let mut stmt = connection.prepare_cached(
            "INSERT INTO work_activity_events
                 (work_id, position, event_id, pending_transfer_json, shareable, episode_shareable)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        stmt.execute(params![
            work_id_str.as_str(),
            project_position,
            event_id.as_str(),
            pending_json,
            i64::from(shareable),
            i64::from(next_episode_shareable),
        ])?;
        if let Some(reason) = excluded_activity_start_reason(event, true, false) {
            increment_excluded_activity_count_on(connection, work_id_str.as_str(), reason)?;
        }
        let started_shareable_episode = shareable
            && matches!(
                event.transition,
                WorkTransition::Claimed { .. } | WorkTransition::HandedOff { .. }
            );
        return Ok(started_shareable_episode);
    }
    if let Some((prev_position, Some(bytes), _)) = latest {
        let pending: WorkClaim = serde_json::from_slice(&bytes).map_err(|_| {
            StoreError::InvalidWorkProjection(
                "work_activity_events pending_transfer_json is malformed".into(),
            )
        })?;
        if matches_pending_successor(&pending, event) {
            let (shareable, next_episode_shareable, promote_prev) =
                classify_activity_shareability(event, false, true, prev_episode_shareable);
            if promote_prev {
                let mut promote_stmt = connection.prepare_cached(
                    "UPDATE work_activity_events
                     SET shareable = 1
                     WHERE work_id = ?1 AND position = ?2",
                )?;
                promote_stmt.execute(params![work_id_str.as_str(), prev_position])?;
            }
            let mut insert_stmt = connection.prepare_cached(
                "INSERT INTO work_activity_events
                     (work_id, position, event_id, pending_transfer_json, shareable, episode_shareable)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
            )?;
            insert_stmt.execute(params![
                work_id_str.as_str(),
                project_position,
                event_id.as_str(),
                i64::from(shareable),
                i64::from(next_episode_shareable),
            ])?;
            if let Some(reason) = excluded_activity_start_reason(event, false, true) {
                increment_excluded_activity_count_on(connection, work_id_str.as_str(), reason)?;
            }
            return Ok(shareable);
        }
    }
    Ok(false)
}

fn increment_excluded_note_count_on(
    connection: &Connection,
    work_id_str: &str,
    category: &str,
    reason: &str,
) -> Result<(), StoreError> {
    let mut stmt = connection.prepare_cached(
        "INSERT INTO work_note_excluded_counts (work_id, category, reason, count)
         VALUES (?1, ?2, ?3, 1)
         ON CONFLICT(work_id, category, reason) DO UPDATE SET count = count + 1",
    )?;
    stmt.execute(params![work_id_str, category, reason])?;
    Ok(())
}

pub(super) fn record_fixed_note_exclusion_on(
    connection: &Connection,
    work_id: WorkId,
    reason: &'static str,
) -> Result<(), StoreError> {
    increment_excluded_note_count_on(connection, &work_id.0.to_string(), "fixed", reason)
}

pub(super) fn run_execution_exclusion_reason(object_kind: &str) -> Option<&'static str> {
    match object_kind {
        "acceptance_evaluation" => Some("evaluation"),
        "named_root_binding" => Some("path binding"),
        "execution_observation" | "unadmitted_execution_observation" => {
            Some("execution observation")
        }
        _ => None,
    }
}

pub(super) fn record_work_evidence_on(
    connection: &Connection,
    project_id: &ProjectId,
    id: &ObjectId,
    evidence: &WorkEvidence,
) -> Result<bool, StoreError> {
    if let Some((category, reason)) = static_note_exclusion(
        evidence.gate.is_some(),
        &evidence.refs,
        &evidence.summary,
        &evidence.actor,
    ) {
        if !is_note_withdrawn_on(connection, project_id, evidence.work_id, id)? {
            increment_excluded_note_count_on(
                connection,
                &evidence.work_id.0.to_string(),
                category,
                reason,
            )?;
        }
        return Ok(false);
    }
    insert_shareable_native_note_on(
        connection,
        project_id,
        evidence.work_id,
        id,
        "run",
        "work_evidence",
    )?;
    Ok(true)
}

pub(super) fn record_work_observation_on(
    connection: &Connection,
    id: &ObjectId,
    observation: &WorkObservation,
) -> Result<bool, StoreError> {
    if let Some((category, reason)) = static_note_exclusion(
        false,
        &observation.refs,
        &observation.summary,
        &observation.actor,
    ) {
        if !is_note_withdrawn_on(connection, &observation.project_id, observation.work_id, id)? {
            increment_excluded_note_count_on(
                connection,
                &observation.work_id.0.to_string(),
                category,
                reason,
            )?;
        }
        return Ok(false);
    }
    insert_shareable_native_note_on(
        connection,
        &observation.project_id,
        observation.work_id,
        id,
        "observation",
        "work_observation",
    )?;
    Ok(true)
}

pub(super) fn record_restored_evidence_on(
    connection: &Connection,
    project_id: &ProjectId,
    id: &ObjectId,
    evidence: &RestoredWorkEvidence,
) -> Result<bool, StoreError> {
    if let Some((category, reason)) = static_note_exclusion(
        evidence.gate.is_some(),
        &evidence.refs,
        &evidence.summary,
        &evidence.actor,
    ) {
        if !is_note_withdrawn_on(connection, project_id, evidence.work_id, id)? {
            increment_excluded_note_count_on(
                connection,
                &evidence.work_id.0.to_string(),
                category,
                reason,
            )?;
        }
        return Ok(false);
    }
    insert_shareable_native_note_on(
        connection,
        project_id,
        evidence.work_id,
        id,
        "restored",
        "work_restored_evidence",
    )?;
    Ok(true)
}

fn is_note_withdrawn_on(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    id: &ObjectId,
) -> Result<bool, StoreError> {
    let work_id_str = work_id.0.to_string();
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_withdrawn_notes
                 WHERE project_id = ?1 AND work_id = ?2 AND note_id = ?3
             )",
        )?
        .query_row(
            params![project_id.0.as_str(), work_id_str.as_str(), id.as_str()],
            |row| row.get::<_, bool>(0),
        )?)
}

fn insert_shareable_native_note_on(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    id: &ObjectId,
    family: &'static str,
    object_kind: &'static str,
) -> Result<(), StoreError> {
    let work_id_str = work_id.0.to_string();
    let withdrawn: i64 = is_note_withdrawn_on(connection, project_id, work_id, id)?.into();
    let mut stmt = connection.prepare_cached(
        "INSERT INTO work_shareable_native_notes (work_id, note_id, withdrawn, family, object_kind)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    stmt.execute(params![
        work_id_str.as_str(),
        id.as_str(),
        withdrawn,
        family,
        object_kind
    ])?;
    Ok(())
}

/// Maintains the `withdrawn` partition of `work_shareable_native_notes` in O(1)
/// when a notes-included baseline withdraws or restores a note ID. Foreign note
/// IDs absent from `work_shareable_native_notes` touch zero rows via `UNIQUE(note_id)`.
pub(in crate::storage::work) fn set_shareable_native_note_withdrawn_on(
    connection: &Connection,
    work_id: WorkId,
    note_id: &ObjectId,
    withdrawn: bool,
) -> Result<(), StoreError> {
    let flag = i64::from(withdrawn);
    let mut stmt = connection.prepare_cached(
        "UPDATE work_shareable_native_notes
         SET withdrawn = ?3
         WHERE work_id = ?1 AND note_id = ?2 AND withdrawn != ?3",
    )?;
    stmt.execute(params![work_id.0.to_string(), note_id.as_str(), flag])?;
    Ok(())
}

/// Result of probing incoming activity episode IDs against this host's local
/// `work_activity_events` index via its UNIQUE `event_id` autoindex.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::storage::work) enum ActivityEchoProbe {
    /// None of the incoming episode IDs belong to this host's local activity.
    None,
    /// One or more incoming episode IDs belong to this host and all are `shareable = 1`.
    ShareableOnly,
    /// At least one incoming episode ID matches a local `shareable = 0` event.
    IncludesNonShareable,
}

/// O(incoming episodes) keyed probe against `work_activity_events`'s UNIQUE
/// `event_id` index. Avoids decoding local excluded-author activity history
/// when incoming activity notices belong to peers or match only shareable
/// local episodes.
pub(in crate::storage::work) fn probe_activity_echoes_for_item<'a>(
    connection: &Connection,
    work_id: WorkId,
    event_ids: impl IntoIterator<Item = &'a ObjectId>,
) -> Result<ActivityEchoProbe, StoreError> {
    let work_id_str = work_id.0.to_string();
    let mut stmt = connection.prepare_cached(
        "SELECT shareable FROM work_activity_events
         WHERE event_id = ?1 AND work_id = ?2",
    )?;
    let mut probe = ActivityEchoProbe::None;
    for event_id in event_ids {
        let shareable: Option<i64> = stmt
            .query_row(params![event_id.as_str(), work_id_str.as_str()], |row| {
                row.get(0)
            })
            .optional()?;
        #[cfg(test)]
        super::cost::sql("probe_activity_echoes", &stmt);
        if let Some(flag) = shareable {
            if flag == 0 {
                return Ok(ActivityEchoProbe::IncludesNonShareable);
            }
            probe = ActivityEchoProbe::ShareableOnly;
        }
    }
    Ok(probe)
}

/// Returns the single local activity episode ID (if any) currently open as
/// `NativeReplay::current` on `active_run_id`, in O(1) from the latest row of
/// `work_activity_events` (PK `(work_id, position)`). Earlier recovered
/// `Started` episodes are intentionally never returned because applying a
/// reported outcome closes only the current episode.
pub(in crate::storage::work) fn current_open_activity_episode_for_run(
    connection: &Connection,
    work_id: WorkId,
    active_run_id: crate::WorkRunId,
) -> Result<Option<ObjectId>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.event_id, o.canonical_json
         FROM work_activity_events AS e
         JOIN objects AS o ON o.object_id = e.event_id
         WHERE e.work_id = ?1
         ORDER BY e.position DESC
         LIMIT 1",
    )?;
    let row: Option<(String, Vec<u8>)> = stmt
        .query_row([work_id.0.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    #[cfg(test)]
    super::cost::sql("current_open_activity_episode", &stmt);
    let Some((event_id_raw, bytes)) = row else {
        return Ok(None);
    };
    let id = ObjectId::from_stored(event_id_raw)
        .ok_or_else(|| StoreError::InvalidWork("invalid activity event id".into()))?;
    let event: WorkEvent = crate::CanonicalObject::stored(&id, bytes)?.decode()?;
    if event.run_id != Some(active_run_id) {
        return Ok(None);
    }
    let starts_current = match &event.transition {
        WorkTransition::Claimed { .. } => !operator_acquisition(&event),
        WorkTransition::HandedOff { .. } => true,
        transition if successor_action(transition) => true,
        _ => false,
    };
    Ok(starts_current.then_some(id))
}

/// O(1) per-ID keyed membership check whether any retained episode ID belongs
/// to this host's local `work_activity_events` for `work_id`.
pub(in crate::storage::work) fn has_any_activity_event_for_item<'a>(
    connection: &Connection,
    work_id: WorkId,
    event_ids: impl IntoIterator<Item = &'a ObjectId>,
) -> Result<bool, StoreError> {
    let work_id_str = work_id.0.to_string();
    let mut stmt = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_activity_events
             WHERE event_id = ?1 AND work_id = ?2
         )",
    )?;
    for event_id in event_ids {
        if stmt.query_row(params![event_id.as_str(), work_id_str.as_str()], |row| {
            row.get::<_, bool>(0)
        })? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Streams strictly shareable (`shareable = 1`) local activity events for
/// `work_id` via partial index `work_activity_events_shareable`, stopping early
/// as soon as `visit` returns `ControlFlow::Break(())`. Returns `true` if
/// stopped early, `false` if exhausted.
pub(in crate::storage::work) fn stream_shareable_activity_events_for_item_labeled(
    connection: &Connection,
    work_id: WorkId,
    #[cfg_attr(not(test), allow(unused_variables))] label: &'static str,
    mut visit: impl FnMut(ObjectId, WorkEvent) -> Result<std::ops::ControlFlow<()>, StoreError>,
) -> Result<bool, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.event_id, o.canonical_json
         FROM work_activity_events AS e INDEXED BY work_activity_events_shareable
         JOIN objects AS o ON o.object_id = e.event_id
         WHERE e.work_id = ?1 AND e.shareable = 1
         ORDER BY e.position ASC",
    )?;
    let mut rows = stmt.query([work_id.0.to_string()])?;
    let mut stopped_early = false;
    while let Some(row) = rows.next()? {
        let raw_id: String = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
        #[cfg(test)]
        super::WORK_EVENT_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        let id = ObjectId::from_stored(raw_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
        let event: WorkEvent = CanonicalObject::stored(&id, bytes)?.decode()?;
        if visit(id, event)?.is_break() {
            stopped_early = true;
            break;
        }
    }
    drop(rows);
    #[cfg(test)]
    super::cost::sql(label, &stmt);
    Ok(stopped_early)
}

/// Loads strictly shareable (`shareable = 1`) local activity events for
/// `work_id` via partial index `work_activity_events_shareable`, skipping all
/// excluded-author claim/release cycles with zero event decodes.
pub(in crate::storage::work) fn load_shareable_activity_events_for_item_labeled(
    connection: &Connection,
    work_id: WorkId,
    #[cfg_attr(not(test), allow(unused_variables))] label: &'static str,
) -> Result<Vec<(ObjectId, WorkEvent)>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.event_id, o.canonical_json
         FROM work_activity_events AS e INDEXED BY work_activity_events_shareable
         JOIN objects AS o ON o.object_id = e.event_id
         WHERE e.work_id = ?1 AND e.shareable = 1
         ORDER BY e.position ASC",
    )?;
    let rows = stmt
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(test)]
    super::cost::sql(label, &stmt);
    let mut out = Vec::with_capacity(rows.len());
    for (raw_id, bytes) in rows {
        #[cfg(test)]
        super::WORK_EVENT_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        let id = ObjectId::from_stored(raw_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
        let event: WorkEvent = CanonicalObject::stored(&id, bytes)?.decode()?;
        out.push((id, event));
    }
    Ok(out)
}

/// Scans `work_activity_events` newest-first for `work_id` and returns the
/// latest `WorkTransition::Disposed` matching `lifecycle` in O(1) without
/// decoding earlier excluded-author claim/release cycles.
pub(in crate::storage::work) fn load_latest_disposal_event_for_item(
    connection: &Connection,
    work_id: WorkId,
    lifecycle: crate::WorkLifecycle,
) -> Result<Option<WorkEvent>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.event_id, o.canonical_json
         FROM work_activity_events AS e
         JOIN objects AS o ON o.object_id = e.event_id
         WHERE e.work_id = ?1
         ORDER BY e.position DESC",
    )?;
    let mut rows = stmt.query([work_id.0.to_string()])?;
    let mut found = None;
    while let Some(row) = rows.next()? {
        let raw_id: String = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
        #[cfg(test)]
        super::WORK_EVENT_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        let id = ObjectId::from_stored(raw_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
        let event: WorkEvent = CanonicalObject::stored(&id, bytes)?.decode()?;
        if matches!(
            event.transition,
            WorkTransition::Disposed {
                lifecycle: disposed,
                ..
            } if disposed == lifecycle
        ) {
            found = Some(event);
            break;
        }
    }
    drop(rows);
    #[cfg(test)]
    super::cost::sql("latest_disposal_event", &stmt);
    Ok(found)
}

/// Loads local activity boundary and first-qualifying operator-transfer successor
/// events for `work_id` in real project-feed order without scanning checkpoints,
/// renewals, revisions, handoff offers/cancellations, or foreign same-ID objects.
pub(in crate::storage::work) fn load_activity_events_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(ObjectId, WorkEvent)>, StoreError> {
    load_activity_events_for_item_labeled(connection, work_id, "activity_events")
}

pub(in crate::storage::work) fn load_activity_events_for_item_labeled(
    connection: &Connection,
    work_id: WorkId,
    #[cfg_attr(not(test), allow(unused_variables))] label: &'static str,
) -> Result<Vec<(ObjectId, WorkEvent)>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.event_id, o.canonical_json
         FROM work_activity_events AS e
         JOIN objects AS o ON o.object_id = e.event_id
         WHERE e.work_id = ?1
         ORDER BY e.position ASC",
    )?;
    let rows = stmt
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(test)]
    super::cost::sql(label, &stmt);
    let mut out = Vec::with_capacity(rows.len());
    for (raw_id, bytes) in rows {
        #[cfg(test)]
        super::WORK_EVENT_DECODE_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        let id = ObjectId::from_stored(raw_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
        let event: WorkEvent = CanonicalObject::stored(&id, bytes)?.decode()?;
        out.push((id, event));
    }
    Ok(out)
}

/// O(1) check whether `work_id` has any non-withdrawn statically-shareable native note.
pub(in crate::storage::work) fn has_shareable_native_notes_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<bool, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_shareable_native_notes
             WHERE work_id = ?1 AND withdrawn = 0
         )",
    )?;
    Ok(stmt.query_row([work_id.0.to_string()], |row| row.get::<_, bool>(0))?)
}

/// Streams non-withdrawn statically-eligible native note IDs for `work_id` in
/// `note_id` order, stopping immediately when `visitor` returns `Ok(false)`.
/// Never scans foreign withdrawals or withdrawn native prefixes.
pub(in crate::storage::work) fn visit_shareable_native_note_ids_for_item(
    connection: &Connection,
    work_id: WorkId,
    mut visitor: impl FnMut(ObjectId, String, String) -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT sn.note_id, sn.family, sn.object_kind
         FROM work_shareable_native_notes sn
         JOIN objects obj ON obj.object_id = sn.note_id
         WHERE sn.work_id = ?1 AND sn.withdrawn = 0
         ORDER BY sn.note_id ASC",
    )?;
    {
        let mut rows = stmt.query([work_id.0.to_string()])?;
        while let Some(row) = rows.next()? {
            let raw_id: String = row.get(0)?;
            let family: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let id = ObjectId::from_stored(raw_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
            if !visitor(id, family, kind)? {
                break;
            }
        }
    }
    #[cfg(test)]
    super::cost::sql("shareable_native_notes", &stmt);
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "transactional projection insert binds exact canonical completion keys"
)]
fn record_completion_supersession_members_on(
    connection: &Connection,
    project_id: &str,
    work_id_str: &str,
    work_id: WorkId,
    completed_at: chrono::DateTime<chrono::Utc>,
    completion_position: i64,
    event_id: &ObjectId,
    seal_id: &ObjectId,
) -> Result<(), StoreError> {
    let seal_obj: CompletionSeal =
        super::load_typed_work_object(connection, seal_id, "completion_seal")?;
    if seal_obj.work_id != work_id || seal_obj.completed_at != completed_at {
        return Err(StoreError::InvalidWorkProjection(
            "completion event disagrees with its seal".into(),
        ));
    }
    let Some(checkpoint_id) = &seal_obj.checkpoint else {
        return Ok(());
    };
    let checkpoint: WorkCheckpoint =
        super::load_typed_work_object(connection, checkpoint_id, "work_checkpoint")?;
    if checkpoint.work_id != work_id {
        return Err(StoreError::InvalidWorkProjection(
            "completion checkpoint crosses its work binding".into(),
        ));
    }
    let mut insert_stmt = connection.prepare_cached(
        "INSERT OR IGNORE INTO work_completion_supersession_members
             (project_id, work_id, member_id, completion_position,
              completion_event_id, seal_id, checkpoint_id, reopen_position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
    )?;
    insert_stmt.execute(params![
        project_id,
        work_id_str,
        checkpoint_id.as_str(),
        completion_position,
        event_id.as_str(),
        seal_id.as_str(),
        checkpoint_id.as_str(),
    ])?;
    for evidence_id in &checkpoint.evidence {
        insert_stmt.execute(params![
            project_id,
            work_id_str,
            evidence_id.as_str(),
            completion_position,
            event_id.as_str(),
            seal_id.as_str(),
            checkpoint_id.as_str(),
        ])?;
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CompletionSupersessionEpisode {
    pub(super) completion_position: i64,
    pub(super) completion_event_id: ObjectId,
    pub(super) seal_id: ObjectId,
    pub(super) checkpoint_id: ObjectId,
    pub(super) reopen_position: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MatchedCompletionSupersessionEpisode {
    pub(super) episode: CompletionSupersessionEpisode,
    pub(super) matched_candidates: Vec<ObjectId>,
}

/// Keyed O(|candidate_ids|) lookup of native completion episodes whose
/// checkpoint or checkpoint evidence intersects `candidate_ids`, preserving
/// the exact matched candidate IDs per episode so callers avoid N x M
/// candidate-by-episode membership scans.
pub(super) fn lookup_completion_supersession_episodes_for_candidates(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    candidate_ids: &BTreeSet<ObjectId>,
) -> Result<Vec<MatchedCompletionSupersessionEpisode>, StoreError> {
    if candidate_ids.is_empty() {
        return Ok(Vec::new());
    }
    lookup_completion_supersession_episodes_for_members(
        connection,
        project_id,
        work_id,
        candidate_ids.iter(),
    )
}

/// Keyed O(1) lookup of native completion episodes referencing a single
/// `member_id` (checkpoint or checkpoint evidence), without allocating a set.
pub(super) fn lookup_completion_supersession_episodes_for_member(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    member_id: &ObjectId,
) -> Result<Vec<CompletionSupersessionEpisode>, StoreError> {
    Ok(lookup_completion_supersession_episodes_for_members(
        connection,
        project_id,
        work_id,
        std::iter::once(member_id),
    )?
    .into_iter()
    .map(|matched| matched.episode)
    .collect())
}

fn lookup_completion_supersession_episodes_for_members<'a>(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    member_ids: impl IntoIterator<Item = &'a ObjectId>,
) -> Result<Vec<MatchedCompletionSupersessionEpisode>, StoreError> {
    let work_id_str = work_id.0.to_string();
    let mut stmt = connection.prepare_cached(
        "SELECT completion_position, completion_event_id, seal_id, checkpoint_id, reopen_position
         FROM work_completion_supersession_members
         WHERE project_id = ?1 AND work_id = ?2 AND member_id = ?3
         ORDER BY completion_position ASC",
    )?;
    let mut by_position: BTreeMap<i64, MatchedCompletionSupersessionEpisode> = BTreeMap::new();
    for member_id in member_ids {
        let mut rows = stmt.query(params![
            project_id.0.as_str(),
            work_id_str.as_str(),
            member_id.as_str(),
        ])?;
        while let Some(row) = rows.next()? {
            let completion_position: i64 = row.get(0)?;
            let raw_event_id: String = row.get(1)?;
            let raw_seal_id: String = row.get(2)?;
            let raw_checkpoint_id: String = row.get(3)?;
            let reopen_position: Option<i64> = row.get(4)?;
            let episode = CompletionSupersessionEpisode {
                completion_position,
                completion_event_id: ObjectId::from_stored(raw_event_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(raw_event_id))?,
                seal_id: ObjectId::from_stored(raw_seal_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(raw_seal_id))?,
                checkpoint_id: ObjectId::from_stored(raw_checkpoint_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(raw_checkpoint_id))?,
                reopen_position,
            };
            if let Some(existing) = by_position.get_mut(&completion_position) {
                if existing.episode != episode {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion supersession projection disagrees within one completion position"
                            .into(),
                    ));
                }
                existing.matched_candidates.push(member_id.clone());
            } else {
                by_position.insert(
                    completion_position,
                    MatchedCompletionSupersessionEpisode {
                        episode,
                        matched_candidates: vec![member_id.clone()],
                    },
                );
            }
        }
    }
    #[cfg(test)]
    super::cost::sql("completion_supersession_members", &stmt);
    Ok(by_position.into_values().collect())
}

/// Keyed O(1) seek on `work_activity_events_shareable` for the highest project
/// feed position of any shareable local activity event on `work_id`.
pub(in crate::storage::work) fn max_shareable_activity_position_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<i64>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT MAX(position)
         FROM work_activity_events
         WHERE work_id = ?1 AND shareable = 1",
    )?;
    let position: Option<i64> = stmt.query_row([work_id.0.to_string()], |row| row.get(0))?;
    #[cfg(test)]
    super::cost::sql("max_shareable_activity_pos", &stmt);
    Ok(position)
}

/// Keyed O(1) lookup of per-reason counts for native activity episodes excluded
/// by static author rules, so counted export avoids decoding excluded history.
pub(super) fn load_excluded_activity_counts_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(String, usize)>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT reason, count
         FROM work_activity_excluded_counts
         WHERE work_id = ?1
         ORDER BY reason ASC",
    )?;
    let counts = stmt
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .map(|row| {
            let (reason, count) = row?;
            let count = usize::try_from(count).map_err(|_| {
                StoreError::InvalidWorkProjection("excluded activity count out of range".into())
            })?;
            Ok((reason, count))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    #[cfg(test)]
    super::cost::sql("excluded_activity_counts", &stmt);
    Ok(counts)
}

/// Keyed O(1) lookup of per-(category, reason) counts for statically excluded
/// native notes, gates, verifications, environments, and run-execution records,
/// so counted notes-enabled export never decodes private note bodies or walks
/// run feeds.
pub(super) fn load_excluded_note_counts_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(String, String, usize)>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT category, reason, count
         FROM work_note_excluded_counts
         WHERE work_id = ?1
         ORDER BY category ASC, reason ASC",
    )?;
    let counts = stmt
        .query_map([work_id.0.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .map(|row| {
            let (category, reason, count) = row?;
            let count = usize::try_from(count).map_err(|_| {
                StoreError::InvalidWorkProjection("excluded note count out of range".into())
            })?;
            Ok((category, reason, count))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    #[cfg(test)]
    super::cost::sql("excluded_note_counts", &stmt);
    Ok(counts)
}

/// Counts non-withdrawn statically-shareable native notes for `work_id` without
/// decoding any note body (used when a restricted task reports `"restricted task"`
/// omission counts).
pub(super) fn count_non_withdrawn_shareable_native_notes_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<usize, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT COUNT(*)
         FROM work_shareable_native_notes sn
         JOIN objects obj ON obj.object_id = sn.note_id
         WHERE sn.work_id = ?1 AND sn.withdrawn = 0",
    )?;
    let count: i64 = stmt.query_row([work_id.0.to_string()], |row| row.get(0))?;
    #[cfg(test)]
    super::cost::sql("shareable_native_note_count", &stmt);
    usize::try_from(count)
        .map_err(|_| StoreError::InvalidWorkProjection("shareable note count out of range".into()))
}

pub(super) fn rebuild(connection: &Connection) -> Result<Vec<String>, StoreError> {
    let mut findings = rebuild_activity_events(connection)?;
    findings.extend(rebuild_shareable_native_notes(connection)?);
    findings.extend(rebuild_completion_supersession_members(connection)?);
    Ok(findings)
}

fn load_utf8_text_set(connection: &Connection, sql: &str) -> Result<HashSet<String>, StoreError> {
    let mut stmt = connection.prepare(sql)?;
    let mut rows = stmt.query([])?;
    let mut set = HashSet::new();
    while let Some(row) = rows.next()? {
        if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)?
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            set.insert(text.to_owned());
        }
    }
    Ok(set)
}

fn rebuild_activity_events(connection: &Connection) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_activity_events", [])?;
    connection.execute("DELETE FROM work_activity_excluded_counts", [])?;
    let mut findings = Vec::new();
    let imported = load_utf8_text_set(
        connection,
        "SELECT object_id FROM work_task_sync_evidence_imported",
    )?;
    let known_items = load_utf8_text_set(connection, "SELECT work_id FROM work_items")?;

    let mut pending_by_work: HashMap<WorkId, PendingSuccessor> = HashMap::new();
    let mut episode_shareable_by_work: HashMap<WorkId, bool> = HashMap::new();
    let mut last_position_by_work: HashMap<WorkId, i64> = HashMap::new();
    let mut excluded_counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut stmt = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, entry.work_id,
                obj.object_kind, obj.canonical_json
         FROM work_feed_entries AS entry
         LEFT JOIN objects AS obj ON obj.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'work_event'
         ORDER BY entry.feed_id ASC, entry.position ASC",
    )?;
    let mut insert_stmt = connection.prepare(
        "INSERT INTO work_activity_events
             (work_id, position, event_id, pending_transfer_json, shareable, episode_shareable)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut promote_stmt = connection.prepare(
        "UPDATE work_activity_events SET shareable = 1 WHERE work_id = ?1 AND position = ?2",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let feed_id: String = row.get(0)?;
        let position: i64 = row.get(1)?;
        let raw_id: String = row.get(2)?;
        let entry_work_id: Option<String> = row.get(3)?;
        let obj_kind: Option<String> = row.get(4)?;
        let bytes: Option<Vec<u8>> = row.get(5)?;
        if imported.contains(&raw_id) {
            findings.push(format!(
                "work_activity_events:{raw_id}:imported_custody_conflict"
            ));
            continue;
        }
        let Some(id) = ObjectId::from_stored(raw_id.clone()) else {
            findings.push(format!("work_activity_events:{raw_id}:invalid_event"));
            continue;
        };
        if obj_kind.as_deref() != Some("work_event") {
            findings.push(format!("work_activity_events:{raw_id}:invalid_event"));
            continue;
        }
        let Some(bytes) = bytes else {
            findings.push(format!("work_activity_events:{raw_id}:invalid_event"));
            continue;
        };
        let Ok(stored) = CanonicalObject::stored(&id, bytes) else {
            findings.push(format!("work_activity_events:{raw_id}:invalid_event"));
            continue;
        };
        let Ok(event) = stored.decode::<WorkEvent>() else {
            findings.push(format!("work_activity_events:{raw_id}:invalid_event"));
            continue;
        };
        let work_id_str = event.work_id.0.to_string();
        if event.project_id.0 != feed_id
            || entry_work_id.as_deref() != Some(work_id_str.as_str())
            || !known_items.contains(&work_id_str)
        {
            findings.push(format!("work_activity_events:{raw_id}:binding_mismatch"));
            continue;
        }
        let pending = pending_by_work.entry(event.work_id).or_default();
        let started_successor = pending.observe(&event).is_some();
        let is_boundary = is_activity_boundary(&event.transition);
        if started_successor || is_boundary {
            let pending_json = if is_boundary {
                pending
                    .waiting_claim()
                    .map(serde_json::to_vec)
                    .transpose()?
            } else {
                None
            };
            let prev_shareable = episode_shareable_by_work
                .get(&event.work_id)
                .copied()
                .unwrap_or(false);
            let (shareable, next_episode_shareable, promote_prev) = classify_activity_shareability(
                &event,
                is_boundary,
                started_successor,
                prev_shareable,
            );
            if promote_prev && let Some(&prev_pos) = last_position_by_work.get(&event.work_id) {
                promote_stmt.execute(params![work_id_str.as_str(), prev_pos])?;
            }
            episode_shareable_by_work.insert(event.work_id, next_episode_shareable);
            last_position_by_work.insert(event.work_id, position);
            match insert_stmt.execute(params![
                work_id_str.as_str(),
                position,
                id.as_str(),
                pending_json,
                i64::from(shareable),
                i64::from(next_episode_shareable),
            ]) {
                Ok(_) => {
                    if let Some(reason) =
                        excluded_activity_start_reason(&event, is_boundary, started_successor)
                    {
                        *excluded_counts
                            .entry((work_id_str.clone(), reason.to_owned()))
                            .or_default() += 1;
                    }
                }
                Err(error)
                    if error.sqlite_error_code()
                        == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    findings.push(format!(
                        "work_activity_events:{raw_id}:projection_constraint"
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    let mut count_stmt = connection.prepare(
        "INSERT INTO work_activity_excluded_counts (work_id, reason, count)
         VALUES (?1, ?2, ?3)",
    )?;
    for ((work_id, reason), count) in excluded_counts {
        count_stmt.execute(params![work_id.as_str(), reason.as_str(), count])?;
    }
    Ok(findings)
}

fn load_withdrawn_note_triples(
    connection: &Connection,
) -> Result<HashSet<(String, String, String)>, StoreError> {
    let mut stmt = connection
        .prepare("SELECT project_id, work_id, note_id FROM work_task_sync_withdrawn_notes")?;
    let mut rows = stmt.query([])?;
    let mut set = HashSet::new();
    while let Some(row) = rows.next()? {
        if let (
            rusqlite::types::ValueRef::Text(p),
            rusqlite::types::ValueRef::Text(w),
            rusqlite::types::ValueRef::Text(n),
        ) = (row.get_ref(0)?, row.get_ref(1)?, row.get_ref(2)?)
            && let (Ok(p), Ok(w), Ok(n)) = (
                std::str::from_utf8(p),
                std::str::from_utf8(w),
                std::str::from_utf8(n),
            )
        {
            set.insert((p.to_owned(), w.to_owned(), n.to_owned()));
        }
    }
    Ok(set)
}

fn rebuild_shareable_native_notes(connection: &Connection) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_shareable_native_notes", [])?;
    connection.execute("DELETE FROM work_note_excluded_counts", [])?;
    let mut findings = Vec::new();
    let imported = load_utf8_text_set(
        connection,
        "SELECT object_id FROM work_task_sync_evidence_imported",
    )?;
    let withdrawn_triples = load_withdrawn_note_triples(connection)?;
    let mut excluded_counts: BTreeMap<(String, String, String), i64> = BTreeMap::new();
    let mut insert_stmt = connection.prepare(
        "INSERT INTO work_shareable_native_notes (work_id, note_id, withdrawn, family, object_kind)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut stmt = connection.prepare(
        "SELECT notes.work_id, item.project_id, notes.note_id, notes.family, obj.object_kind, obj.canonical_json
         FROM (
             SELECT work_id, evidence_id AS note_id, 'run' AS family
             FROM work_run_evidence
             UNION ALL
             SELECT work_id, evidence_id AS note_id, 'restored' AS family
             FROM work_restored_evidence
             UNION ALL
             SELECT work_id, observation_id AS note_id, 'observation' AS family
             FROM work_observations
         ) AS notes
         LEFT JOIN work_items AS item ON item.work_id = notes.work_id
         LEFT JOIN objects AS obj ON obj.object_id = notes.note_id
         ORDER BY notes.work_id ASC, notes.note_id ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let row_work_id: String = row.get(0)?;
        let row_project_id: Option<String> = row.get(1)?;
        let raw_id: String = row.get(2)?;
        let family: String = row.get(3)?;
        let obj_kind: Option<String> = row.get(4)?;
        let bytes: Option<Vec<u8>> = row.get(5)?;
        if imported.contains(&raw_id) {
            findings.push(format!(
                "work_shareable_native_notes:{raw_id}:imported_custody_conflict"
            ));
            continue;
        }
        let is_withdrawn = row_project_id.as_deref().is_some_and(|project_id| {
            withdrawn_triples.contains(&(
                project_id.to_owned(),
                row_work_id.clone(),
                raw_id.clone(),
            ))
        });
        let expected_kind = match family.as_str() {
            "run" => "work_evidence",
            "restored" => "work_restored_evidence",
            "observation" => "work_observation",
            _ => continue,
        };
        // Non-generic typed evidence rows in `work_run_evidence` (verification,
        // environment, imported, remote verification) are never shareable notes;
        // verification and environment records contribute fixed omission counts.
        if family == "run" {
            match obj_kind.as_deref() {
                Some("verification_evidence") => {
                    if row_project_id.is_some() && !is_withdrawn {
                        *excluded_counts
                            .entry((
                                row_work_id,
                                "fixed".to_owned(),
                                "host verification".to_owned(),
                            ))
                            .or_default() += 1;
                    }
                    continue;
                }
                Some("environment_evidence") => {
                    if row_project_id.is_some() && !is_withdrawn {
                        *excluded_counts
                            .entry((row_work_id, "fixed".to_owned(), "environment".to_owned()))
                            .or_default() += 1;
                    }
                    continue;
                }
                Some("imported_evidence_consumption" | "remote_verification_association") => {
                    continue;
                }
                _ => {}
            }
        }
        if obj_kind.as_deref() != Some(expected_kind) {
            findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
            continue;
        }
        let Some(id) = ObjectId::from_stored(raw_id.clone()) else {
            findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
            continue;
        };
        let Some(bytes) = bytes else {
            findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
            continue;
        };
        let Ok(stored) = CanonicalObject::stored(&id, bytes) else {
            findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
            continue;
        };
        let exclusion = match family.as_str() {
            "run" => match stored.decode::<WorkEvidence>() {
                Ok(evidence) => {
                    if evidence.work_id.0.to_string() != row_work_id {
                        findings.push(format!(
                            "work_shareable_native_notes:{raw_id}:binding_mismatch"
                        ));
                        continue;
                    }
                    static_note_exclusion(
                        evidence.gate.is_some(),
                        &evidence.refs,
                        &evidence.summary,
                        &evidence.actor,
                    )
                }
                Err(_) => {
                    findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
                    continue;
                }
            },
            "restored" => match stored.decode::<RestoredWorkEvidence>() {
                Ok(evidence) => {
                    if evidence.work_id.0.to_string() != row_work_id {
                        findings.push(format!(
                            "work_shareable_native_notes:{raw_id}:binding_mismatch"
                        ));
                        continue;
                    }
                    static_note_exclusion(
                        evidence.gate.is_some(),
                        &evidence.refs,
                        &evidence.summary,
                        &evidence.actor,
                    )
                }
                Err(_) => {
                    findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
                    continue;
                }
            },
            "observation" => match stored.decode::<WorkObservation>() {
                Ok(observation) => {
                    if observation.work_id.0.to_string() != row_work_id {
                        findings.push(format!(
                            "work_shareable_native_notes:{raw_id}:binding_mismatch"
                        ));
                        continue;
                    }
                    static_note_exclusion(
                        false,
                        &observation.refs,
                        &observation.summary,
                        &observation.actor,
                    )
                }
                Err(_) => {
                    findings.push(format!("work_shareable_native_notes:{raw_id}:invalid_note"));
                    continue;
                }
            },
            _ => continue,
        };
        if let Some((category, reason)) = exclusion {
            if row_project_id.is_some() && !is_withdrawn {
                *excluded_counts
                    .entry((row_work_id, category.to_owned(), reason.to_owned()))
                    .or_default() += 1;
            }
            continue;
        }
        let withdrawn = i64::from(is_withdrawn);
        match insert_stmt.execute(params![
            row_work_id.as_str(),
            id.as_str(),
            withdrawn,
            family.as_str(),
            expected_kind
        ]) {
            Ok(_) => {}
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            {
                findings.push(format!(
                    "work_shareable_native_notes:{raw_id}:projection_constraint"
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    collect_remote_and_run_excluded_note_counts(
        connection,
        &withdrawn_triples,
        &mut excluded_counts,
    )?;
    let mut excl_stmt = connection.prepare(
        "INSERT INTO work_note_excluded_counts (work_id, category, reason, count)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for ((work_id, category, reason), count) in excluded_counts {
        if count > 0 {
            excl_stmt.execute(params![work_id, category, reason, count])?;
        }
    }
    Ok(findings)
}

fn collect_remote_and_run_excluded_note_counts(
    connection: &Connection,
    withdrawn_triples: &HashSet<(String, String, String)>,
    excluded_counts: &mut BTreeMap<(String, String, String), i64>,
) -> Result<(), StoreError> {
    let mut remote_stmt = connection.prepare(
        "SELECT item.work_id, item.project_id, object.object_id
         FROM work_items item CROSS JOIN objects object
           INDEXED BY objects_work_remote_association_item
         WHERE object.object_kind = 'remote_verification_association'
           AND json_extract(CAST(object.canonical_json AS TEXT), '$.request.association.binding.work_id') = item.work_id
           AND json_extract(CAST(object.canonical_json AS TEXT), '$.project_id') = item.project_id
           AND EXISTS(SELECT 1 FROM work_feed_entries entry
             WHERE entry.feed_kind = 'root_work' AND entry.feed_id = item.root_id
               AND entry.object_id = object.object_id)",
    )?;
    let mut remote_rows = remote_stmt.query([])?;
    while let Some(row) = remote_rows.next()? {
        let work_id: String = row.get(0)?;
        let project_id: String = row.get(1)?;
        let object_id: String = row.get(2)?;
        if !withdrawn_triples.contains(&(project_id, work_id.clone(), object_id)) {
            *excluded_counts
                .entry((work_id, "fixed".to_owned(), "host verification".to_owned()))
                .or_default() += 1;
        }
    }
    let mut run_stmt = connection.prepare(
        "SELECT run.work_id, entry.object_kind, count(DISTINCT entry.object_id)
         FROM work_runs run JOIN work_feed_entries entry
           ON entry.feed_kind = 'run_execution' AND entry.feed_id = run.run_id
         WHERE entry.object_kind IN ('acceptance_evaluation',
             'execution_observation', 'unadmitted_execution_observation', 'named_root_binding')
         GROUP BY run.work_id, entry.object_kind",
    )?;
    let mut run_rows = run_stmt.query([])?;
    while let Some(row) = run_rows.next()? {
        let work_id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let count: i64 = row.get(2)?;
        if let Some(reason) = run_execution_exclusion_reason(&kind)
            && count > 0
        {
            *excluded_counts
                .entry((work_id, "fixed".to_owned(), reason.to_owned()))
                .or_default() += count;
        }
    }
    Ok(())
}

pub(super) fn verify(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    verify_activity_events(connection, checked, invalid)?;
    verify_shareable_native_notes(connection, checked, invalid)?;
    verify_completion_supersession_members(connection, checked, invalid)?;
    Ok(())
}

type SupersessionMemberRow = (String, i64, String, String, String, Option<i64>);

fn derive_completion_supersession_members(
    connection: &Connection,
    findings: Option<&mut Vec<String>>,
) -> Result<BTreeMap<(String, String), BTreeSet<SupersessionMemberRow>>, StoreError> {
    let mut findings = findings;
    let imported = load_utf8_text_set(
        connection,
        "SELECT object_id FROM work_task_sync_evidence_imported",
    )?;
    let mut open_by_key: HashMap<(String, String), Vec<SupersessionMemberRow>> = HashMap::new();
    let mut derived: BTreeMap<(String, String), BTreeSet<SupersessionMemberRow>> = BTreeMap::new();

    let mut stmt = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, entry.work_id,
                obj.canonical_json
         FROM work_feed_entries AS entry
         JOIN objects AS obj ON obj.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'work_event'
           AND obj.object_kind = 'work_event'
           AND json_valid(obj.canonical_json) = 1
           AND json_extract(obj.canonical_json, '$.transition.kind') IN ('completed', 'reopened')
         ORDER BY entry.feed_id ASC, entry.position ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let feed_id: String = row.get(0)?;
        let position: i64 = row.get(1)?;
        let raw_event_id: String = row.get(2)?;
        let row_work_id: Option<String> = row.get(3)?;
        let bytes: Vec<u8> = row.get(4)?;
        if imported.contains(&raw_event_id) {
            continue;
        }
        let Some(event_id) = ObjectId::from_stored(raw_event_id.clone()) else {
            if let Some(findings) = findings.as_deref_mut() {
                findings.push(format!(
                    "work_completion_supersession_members:{raw_event_id}:invalid_event"
                ));
            }
            continue;
        };
        let Ok(stored) = CanonicalObject::stored(&event_id, bytes) else {
            if let Some(findings) = findings.as_deref_mut() {
                findings.push(format!(
                    "work_completion_supersession_members:{raw_event_id}:invalid_event"
                ));
            }
            continue;
        };
        let Ok(event) = stored.decode::<WorkEvent>() else {
            if let Some(findings) = findings.as_deref_mut() {
                findings.push(format!(
                    "work_completion_supersession_members:{raw_event_id}:invalid_event"
                ));
            }
            continue;
        };
        let work_id_str = event.work_id.0.to_string();
        if event.project_id.0 != feed_id || row_work_id.as_deref() != Some(work_id_str.as_str()) {
            if let Some(findings) = findings.as_deref_mut() {
                findings.push(format!(
                    "work_completion_supersession_members:{raw_event_id}:binding_mismatch"
                ));
            }
            continue;
        }
        let key = (feed_id, work_id_str);
        match &event.transition {
            WorkTransition::Completed { seal } => {
                let seal_obj = match super::load_typed_work_object::<CompletionSeal>(
                    connection,
                    seal,
                    "completion_seal",
                ) {
                    Ok(seal_obj)
                        if seal_obj.work_id == event.work_id
                            && seal_obj.completed_at == event.created_at =>
                    {
                        seal_obj
                    }
                    _ => {
                        if let Some(findings) = findings.as_deref_mut() {
                            findings.push(format!(
                                "work_completion_supersession_members:{raw_event_id}:invalid_seal"
                            ));
                        }
                        continue;
                    }
                };
                let Some(checkpoint_id) = &seal_obj.checkpoint else {
                    continue;
                };
                let checkpoint = match super::load_typed_work_object::<WorkCheckpoint>(
                    connection,
                    checkpoint_id,
                    "work_checkpoint",
                ) {
                    Ok(checkpoint) if checkpoint.work_id == event.work_id => checkpoint,
                    _ => {
                        if let Some(findings) = findings.as_deref_mut() {
                            findings.push(format!(
                                "work_completion_supersession_members:{raw_event_id}:invalid_checkpoint"
                            ));
                        }
                        continue;
                    }
                };
                let mut members = BTreeSet::new();
                members.insert(checkpoint_id.as_str().to_owned());
                for evidence_id in &checkpoint.evidence {
                    members.insert(evidence_id.as_str().to_owned());
                }
                let open = open_by_key.entry(key).or_default();
                for member_id in members {
                    open.push((
                        member_id,
                        position,
                        event_id.as_str().to_owned(),
                        seal.as_str().to_owned(),
                        checkpoint_id.as_str().to_owned(),
                        None,
                    ));
                }
            }
            WorkTransition::Reopened { .. } => {
                if let Some(open) = open_by_key.get_mut(&key) {
                    let mut remaining = Vec::new();
                    let target = derived.entry(key).or_default();
                    for mut entry in open.drain(..) {
                        if entry.1 < position {
                            entry.5 = Some(position);
                            target.insert(entry);
                        } else {
                            remaining.push(entry);
                        }
                    }
                    *open = remaining;
                }
            }
            _ => {}
        }
    }
    for (key, open) in open_by_key {
        if !open.is_empty() {
            derived.entry(key).or_default().extend(open);
        }
    }
    Ok(derived)
}

fn rebuild_completion_supersession_members(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_completion_supersession_members", [])?;
    let mut findings = Vec::new();
    let derived = derive_completion_supersession_members(connection, Some(&mut findings))?;
    let mut insert_stmt = connection.prepare_cached(
        "INSERT INTO work_completion_supersession_members
             (project_id, work_id, member_id, completion_position,
              completion_event_id, seal_id, checkpoint_id, reopen_position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for ((project_id, work_id), rows) in derived {
        for (member_id, completion_position, event_id, seal_id, checkpoint_id, reopen_position) in
            rows
        {
            match insert_stmt.execute(params![
                project_id.as_str(),
                work_id.as_str(),
                member_id.as_str(),
                completion_position,
                event_id.as_str(),
                seal_id.as_str(),
                checkpoint_id.as_str(),
                reopen_position,
            ]) {
                Ok(_) => {}
                Err(error)
                    if error.sqlite_error_code()
                        == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    findings.push(format!(
                        "work_completion_supersession_members:{project_id}:{work_id}:{member_id}:projection_constraint"
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(findings)
}

fn verify_completion_supersession_members(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let expected = derive_completion_supersession_members(connection, None)?;
    let mut actual: BTreeMap<(String, String), BTreeSet<SupersessionMemberRow>> = BTreeMap::new();
    let mut stored_stmt = connection.prepare(
        "SELECT project_id, work_id, member_id, completion_position,
                completion_event_id, seal_id, checkpoint_id, reopen_position
         FROM work_completion_supersession_members
         ORDER BY project_id ASC, work_id ASC, member_id ASC, completion_position ASC",
    )?;
    let stored_rows = stored_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;
    for row in stored_rows {
        let (
            project_id,
            work_id,
            member_id,
            completion_position,
            event_id,
            seal_id,
            checkpoint_id,
            reopen_position,
        ) = row?;
        actual.entry((project_id, work_id)).or_default().insert((
            member_id,
            completion_position,
            event_id,
            seal_id,
            checkpoint_id,
            reopen_position,
        ));
    }
    let all_keys: BTreeSet<(String, String)> =
        expected.keys().chain(actual.keys()).cloned().collect();
    for key in all_keys {
        *checked += 1;
        if expected.get(&key) != actual.get(&key) {
            invalid.push(format!(
                "work_completion_supersession_members:{}:{}",
                key.0, key.1
            ));
        }
    }
    Ok(())
}

type ActivityRow = (i64, String, Option<Vec<u8>>, i64, i64);

fn verify_activity_events(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let imported = load_utf8_text_set(
        connection,
        "SELECT object_id FROM work_task_sync_evidence_imported",
    )?;
    let known_items = load_utf8_text_set(connection, "SELECT work_id FROM work_items")?;

    let mut expected: BTreeMap<String, Vec<ActivityRow>> = BTreeMap::new();
    let mut expected_excluded: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let mut pending_by_work: HashMap<WorkId, PendingSuccessor> = HashMap::new();
    let mut episode_shareable_by_work: HashMap<WorkId, bool> = HashMap::new();
    let mut stmt = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, entry.work_id,
                obj.object_kind, obj.canonical_json
         FROM work_feed_entries AS entry
         LEFT JOIN objects AS obj ON obj.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'work_event'
         ORDER BY entry.feed_id ASC, entry.position ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let feed_id: String = row.get(0)?;
        let position: i64 = row.get(1)?;
        let raw_id: String = row.get(2)?;
        let entry_work_id: Option<String> = row.get(3)?;
        let obj_kind: Option<String> = row.get(4)?;
        let bytes: Option<Vec<u8>> = row.get(5)?;
        if imported.contains(&raw_id) || obj_kind.as_deref() != Some("work_event") {
            continue;
        }
        let Some(id) = ObjectId::from_stored(raw_id) else {
            continue;
        };
        let Some(bytes) = bytes else {
            continue;
        };
        let Ok(stored) = CanonicalObject::stored(&id, bytes) else {
            continue;
        };
        let Ok(event) = stored.decode::<WorkEvent>() else {
            continue;
        };
        let work_id_str = event.work_id.0.to_string();
        if event.project_id.0 != feed_id
            || entry_work_id.as_deref() != Some(work_id_str.as_str())
            || !known_items.contains(&work_id_str)
        {
            continue;
        }
        let pending = pending_by_work.entry(event.work_id).or_default();
        let started_successor = pending.observe(&event).is_some();
        let is_boundary = is_activity_boundary(&event.transition);
        if started_successor || is_boundary {
            let pending_json = if is_boundary {
                pending
                    .waiting_claim()
                    .map(serde_json::to_vec)
                    .transpose()?
            } else {
                None
            };
            let prev_shareable = episode_shareable_by_work
                .get(&event.work_id)
                .copied()
                .unwrap_or(false);
            let (shareable, next_episode_shareable, promote_prev) = classify_activity_shareability(
                &event,
                is_boundary,
                started_successor,
                prev_shareable,
            );
            episode_shareable_by_work.insert(event.work_id, next_episode_shareable);
            if let Some(reason) =
                excluded_activity_start_reason(&event, is_boundary, started_successor)
            {
                *expected_excluded
                    .entry(work_id_str.clone())
                    .or_default()
                    .entry(reason.to_owned())
                    .or_default() += 1;
            }
            let entry_list = expected.entry(work_id_str).or_default();
            if promote_prev && let Some(prev_row) = entry_list.last_mut() {
                prev_row.3 = 1;
            }
            entry_list.push((
                position,
                id.as_str().to_owned(),
                pending_json,
                i64::from(shareable),
                i64::from(next_episode_shareable),
            ));
        }
    }

    let mut actual: BTreeMap<String, Vec<ActivityRow>> = BTreeMap::new();
    let mut stored_stmt = connection.prepare(
        "SELECT work_id, position, event_id, pending_transfer_json, shareable, episode_shareable
         FROM work_activity_events
         ORDER BY work_id ASC, position ASC",
    )?;
    let stored_rows = stored_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<Vec<u8>>>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    for row in stored_rows {
        let (work_id, position, event_id, pending_json, shareable, episode_shareable) = row?;
        actual.entry(work_id).or_default().push((
            position,
            event_id,
            pending_json,
            shareable,
            episode_shareable,
        ));
    }

    let all_works: BTreeSet<String> = expected.keys().chain(actual.keys()).cloned().collect();
    for work_id in all_works {
        *checked += 1;
        if expected.get(&work_id) != actual.get(&work_id) {
            invalid.push(format!("work_activity_events:{work_id}"));
        }
    }

    let mut actual_excluded: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let mut excluded_stmt = connection.prepare(
        "SELECT work_id, reason, count
         FROM work_activity_excluded_counts
         ORDER BY work_id ASC, reason ASC",
    )?;
    let excluded_rows = excluded_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in excluded_rows {
        let (work_id, reason, count) = row?;
        actual_excluded
            .entry(work_id)
            .or_default()
            .insert(reason, count);
    }
    let all_excluded_works: BTreeSet<String> = expected_excluded
        .keys()
        .chain(actual_excluded.keys())
        .cloned()
        .collect();
    for work_id in all_excluded_works {
        *checked += 1;
        if expected_excluded.get(&work_id) != actual_excluded.get(&work_id) {
            invalid.push(format!("work_activity_excluded_counts:{work_id}"));
        }
    }
    Ok(())
}

type ShareableNoteRow = (String, i64, String, String);

fn verify_shareable_native_notes(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let imported = load_utf8_text_set(
        connection,
        "SELECT object_id FROM work_task_sync_evidence_imported",
    )?;
    let withdrawn_triples = load_withdrawn_note_triples(connection)?;

    let mut expected: BTreeMap<String, BTreeSet<ShareableNoteRow>> = BTreeMap::new();
    let mut expected_excluded_flat: BTreeMap<(String, String, String), i64> = BTreeMap::new();
    let mut stmt = connection.prepare(
        "SELECT notes.work_id, item.project_id, notes.note_id, notes.family, obj.object_kind, obj.canonical_json
         FROM (
             SELECT work_id, evidence_id AS note_id, 'run' AS family
             FROM work_run_evidence
             UNION ALL
             SELECT work_id, evidence_id AS note_id, 'restored' AS family
             FROM work_restored_evidence
             UNION ALL
             SELECT work_id, observation_id AS note_id, 'observation' AS family
             FROM work_observations
         ) AS notes
         LEFT JOIN work_items AS item ON item.work_id = notes.work_id
         LEFT JOIN objects AS obj ON obj.object_id = notes.note_id
         ORDER BY notes.work_id ASC, notes.note_id ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let row_work_id: String = row.get(0)?;
        let row_project_id: Option<String> = row.get(1)?;
        let raw_id: String = row.get(2)?;
        let family: String = row.get(3)?;
        let obj_kind: Option<String> = row.get(4)?;
        let bytes: Option<Vec<u8>> = row.get(5)?;
        if imported.contains(&raw_id) {
            continue;
        }
        let is_withdrawn = row_project_id.as_deref().is_some_and(|project_id| {
            withdrawn_triples.contains(&(
                project_id.to_owned(),
                row_work_id.clone(),
                raw_id.clone(),
            ))
        });
        let expected_kind = match family.as_str() {
            "run" => "work_evidence",
            "restored" => "work_restored_evidence",
            "observation" => "work_observation",
            _ => continue,
        };
        if family == "run" {
            match obj_kind.as_deref() {
                Some("verification_evidence") => {
                    if row_project_id.is_some() && !is_withdrawn {
                        *expected_excluded_flat
                            .entry((
                                row_work_id,
                                "fixed".to_owned(),
                                "host verification".to_owned(),
                            ))
                            .or_default() += 1;
                    }
                    continue;
                }
                Some("environment_evidence") => {
                    if row_project_id.is_some() && !is_withdrawn {
                        *expected_excluded_flat
                            .entry((row_work_id, "fixed".to_owned(), "environment".to_owned()))
                            .or_default() += 1;
                    }
                    continue;
                }
                Some("imported_evidence_consumption" | "remote_verification_association") => {
                    continue;
                }
                _ => {}
            }
        }
        if obj_kind.as_deref() != Some(expected_kind) {
            continue;
        }
        let Some(id) = ObjectId::from_stored(raw_id) else {
            continue;
        };
        let Some(bytes) = bytes else {
            continue;
        };
        let Ok(stored) = CanonicalObject::stored(&id, bytes) else {
            continue;
        };
        let decoded_exclusion = match family.as_str() {
            "run" => stored.decode::<WorkEvidence>().ok().and_then(|evidence| {
                (evidence.work_id.0.to_string() == row_work_id).then(|| {
                    static_note_exclusion(
                        evidence.gate.is_some(),
                        &evidence.refs,
                        &evidence.summary,
                        &evidence.actor,
                    )
                })
            }),
            "restored" => stored
                .decode::<RestoredWorkEvidence>()
                .ok()
                .and_then(|evidence| {
                    (evidence.work_id.0.to_string() == row_work_id).then(|| {
                        static_note_exclusion(
                            evidence.gate.is_some(),
                            &evidence.refs,
                            &evidence.summary,
                            &evidence.actor,
                        )
                    })
                }),
            "observation" => stored
                .decode::<WorkObservation>()
                .ok()
                .and_then(|observation| {
                    (observation.work_id.0.to_string() == row_work_id).then(|| {
                        static_note_exclusion(
                            false,
                            &observation.refs,
                            &observation.summary,
                            &observation.actor,
                        )
                    })
                }),
            _ => None,
        };
        let Some(exclusion) = decoded_exclusion else {
            continue;
        };
        if let Some((category, reason)) = exclusion {
            if row_project_id.is_some() && !is_withdrawn {
                *expected_excluded_flat
                    .entry((row_work_id, category.to_owned(), reason.to_owned()))
                    .or_default() += 1;
            }
            continue;
        }
        let withdrawn = i64::from(is_withdrawn);
        expected.entry(row_work_id).or_default().insert((
            id.as_str().to_owned(),
            withdrawn,
            family,
            expected_kind.to_owned(),
        ));
    }

    let mut actual: BTreeMap<String, BTreeSet<ShareableNoteRow>> = BTreeMap::new();
    let mut stored_stmt = connection.prepare(
        "SELECT work_id, note_id, withdrawn, family, object_kind
         FROM work_shareable_native_notes
         ORDER BY work_id ASC, note_id ASC",
    )?;
    let stored_rows = stored_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    for row in stored_rows {
        let (work_id, note_id, withdrawn, family, kind) = row?;
        actual
            .entry(work_id)
            .or_default()
            .insert((note_id, withdrawn, family, kind));
    }

    let all_works: BTreeSet<String> = expected.keys().chain(actual.keys()).cloned().collect();
    for work_id in all_works {
        *checked += 1;
        if expected.get(&work_id) != actual.get(&work_id) {
            invalid.push(format!("work_shareable_native_notes:{work_id}"));
        }
    }

    collect_remote_and_run_excluded_note_counts(
        connection,
        &withdrawn_triples,
        &mut expected_excluded_flat,
    )?;
    let mut expected_excluded: BTreeMap<String, BTreeMap<(String, String), i64>> = BTreeMap::new();
    for ((work_id, category, reason), count) in expected_excluded_flat {
        if count > 0 {
            expected_excluded
                .entry(work_id)
                .or_default()
                .insert((category, reason), count);
        }
    }
    let mut actual_excluded: BTreeMap<String, BTreeMap<(String, String), i64>> = BTreeMap::new();
    let mut stored_excl_stmt = connection.prepare(
        "SELECT work_id, category, reason, count
         FROM work_note_excluded_counts
         ORDER BY work_id ASC, category ASC, reason ASC",
    )?;
    let stored_excl_rows = stored_excl_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in stored_excl_rows {
        let (work_id, category, reason, count) = row?;
        actual_excluded
            .entry(work_id)
            .or_default()
            .insert((category, reason), count);
    }
    let all_excl_works: BTreeSet<String> = expected_excluded
        .keys()
        .chain(actual_excluded.keys())
        .cloned()
        .collect();
    for work_id in all_excl_works {
        *checked += 1;
        if expected_excluded.get(&work_id) != actual_excluded.get(&work_id) {
            invalid.push(format!("work_note_excluded_counts:{work_id}"));
        }
    }
    Ok(())
}

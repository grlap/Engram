//! Blocker projection readers.

use super::{
    Connection, ObjectId, OptionalExtension, StoreError, WorkBlocker, WorkId, WorkTransition,
    native_work_event_optional, params,
};

pub(in crate::storage) fn load_active_blocker_projections(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<WorkBlocker>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT blocker_json
         FROM work_blockers
         WHERE work_id = ?1 AND state = 'active'
         ORDER BY blocker_id",
    )?;
    statement
        .query_map([work_id.0.to_string()], |row| {
            super::super::search_budget::record_row(connection, row)?;
            row.get::<_, Vec<u8>>(0)
        })?
        .map(|row| decode_blocker_row(work_id, &row?, None, "active"))
        .collect()
}

/// The cleared blocker `blocker_id` of `work_id` as it was recorded when it
/// was raised. `None` when the item holds no cleared blocker of that id.
pub(in crate::storage) fn load_cleared_blocker_projection(
    connection: &Connection,
    work_id: WorkId,
    blocker_id: &str,
) -> Result<Option<WorkBlocker>, StoreError> {
    connection
        .query_row(
            "SELECT blocker_json
             FROM work_blockers
             WHERE blocker_id = ?1 AND work_id = ?2 AND state = 'cleared'",
            params![blocker_id, work_id.0.to_string()],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?
        .map(|bytes| decode_blocker_row(work_id, &bytes, Some(blocker_id), "cleared"))
        .transpose()
}

/// The blocker whose clear moved `work_id` to `revision`: the cleared row
/// whose clear event is the item's native unblock event at that revision.
/// `None` when the item's change to that revision cleared no blocker.
pub(in crate::storage) fn load_blocker_cleared_at(
    connection: &Connection,
    work_id: WorkId,
    revision: i64,
) -> Result<Option<WorkBlocker>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT blocker_id, cleared_event_id FROM work_blockers
         WHERE work_id = ?1 AND state = 'cleared' AND cleared_event_id IS NOT NULL
         ORDER BY blocker_id",
    )?;
    let cleared = statement
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (blocker_id, event_id) in cleared {
        let event_id = ObjectId::from_stored(event_id.clone())
            .ok_or(StoreError::InvalidStoredKey(event_id))?;
        let clears_at_revision =
            native_work_event_optional(connection, &event_id)?.is_some_and(|event| {
                event.work_id == work_id
                    && event.revision == revision
                    && matches!(
                        event.transition,
                        WorkTransition::Unblocked { blocker_id: ref cleared }
                            if cleared == &blocker_id
                    )
            });
        if clears_at_revision {
            return load_cleared_blocker_projection(connection, work_id, &blocker_id);
        }
    }
    Ok(None)
}

fn decode_blocker_row(
    work_id: WorkId,
    bytes: &[u8],
    expected_id: Option<&str>,
    state: &str,
) -> Result<WorkBlocker, StoreError> {
    let blocker: WorkBlocker = serde_json::from_slice(bytes)?;
    if blocker.work_id != work_id
        || expected_id.is_some_and(|expected| blocker.blocker_id != expected)
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "{state} blocker {} differs from its projection binding",
            blocker.blocker_id
        )));
    }
    Ok(blocker)
}

//! Expand only the selected page, on the caller's read snapshot. Each
//! `json_each` walks at most 1,000 IDs. CROSS JOIN keeps those IDs on the
//! outside of indexed lookups. The array key preserves the caller's order
//! (including priority order) without sorting JSON bodies in SQLite.
use super::super::{
    ProjectedRun, WorkBlocker, WorkClaimState, WorkPrerequisiteState,
    derive_projected_availability_with_run, projected_prerequisite_state,
};
use super::{
    Connection, DateTime, ReadyWork, StoreError, Utc, WorkClaim, WorkId, WorkItem, params,
    parse_work_id, search_budget,
};

struct Entry {
    work: WorkItem,
    run: Option<ProjectedRun>,
    holder: Option<WorkClaim>,
    blockers: Vec<WorkBlocker>,
    prerequisites: Vec<(WorkId, WorkPrerequisiteState)>,
}

pub(super) fn load(
    connection: &Connection,
    ids: &[WorkId],
    now: DateTime<Utc>,
    mut holders: Option<&mut Vec<WorkClaim>>,
) -> Result<Vec<ReadyWork>, StoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let keys = serde_json::to_string(ids)?;
    let mut entries = items(connection, ids, &keys, now, holders.is_some())?;
    // Keep both one-to-many reads separate. An item with B blockers and P
    // prerequisites contributes B + P rows, even when either side is empty.
    blockers(connection, &keys, &mut entries)?;
    prerequisites(connection, &keys, &mut entries)?;
    entries
        .into_iter()
        .map(|mut entry| {
            entry
                .blockers
                .sort_unstable_by(|a, b| a.blocker_id.cmp(&b.blocker_id));
            entry.prerequisites.sort_unstable_by_key(|(id, _)| *id);
            if let (Some(holders), Some(holder)) = (&mut holders, entry.holder) {
                holders.push(holder);
            }
            derive_projected_availability_with_run(
                connection,
                entry.work,
                entry.blockers,
                entry.prerequisites,
                now,
                entry.run,
            )
        })
        .collect()
}

// The array contains at most 1,000 IDs. Read a checked u16 ordinal
// and widen it to the native slice index.
fn page_index(row: &rusqlite::Row<'_>) -> rusqlite::Result<usize> {
    row.get::<_, u16>(0).map(usize::from)
}

// Borrow the already charged SQLite value for the duration of decoding.
fn blob<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<&'a [u8]> {
    Ok(row.get_ref(column)?.as_blob()?)
}

fn items(
    connection: &Connection,
    ids: &[WorkId],
    keys: &str,
    now: DateTime<Utc>,
    include_holders: bool,
) -> Result<Vec<Entry>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT page.key, item.item_json, execution.root_execution_id IS NOT NULL,
                run.last_checkpoint_id, claim.state, claim.expires_at_ms,
                CASE WHEN ?2 THEN claim.claim_json END
         FROM json_each(?1) page
         CROSS JOIN work_items item ON item.work_id = page.value
         LEFT JOIN work_runs run ON run.run_id = item.active_run_id AND run.work_id = item.work_id
         LEFT JOIN work_root_executions execution
           ON execution.root_execution_id = run.root_execution_id
          AND execution.project_id = item.project_id AND execution.root_id = item.root_id
          AND execution.state = 'active'
         LEFT JOIN work_claims claim ON claim.run_id = item.active_run_id",
    )?;
    let mut rows = statement.query(params![keys, include_holders])?;
    let mut entries = Vec::with_capacity(ids.len());
    entries.resize_with(ids.len(), || None);
    while let Some(row) = rows.next()? {
        search_budget::record_row(connection, row)?;
        let index = page_index(row)?;
        let id = ids[index];
        #[cfg(test)]
        crate::storage::work::WORK_ITEM_PROJECTION_DECODE_COUNT
            .with(|count| count.set(count.get().saturating_add(1)));
        let work: WorkItem = serde_json::from_slice(blob(row, 1)?)?;
        if work.work_id != id || work.schema_version != crate::schema::SCHEMA_VERSION {
            return Err(StoreError::InvalidWorkProjection(format!(
                "work item {id:?} differs from its projection binding"
            )));
        }
        let run = if work.active_run_id.is_some() {
            Some(ProjectedRun {
                active_root: row.get(2)?,
                checkpoint: row.get(3)?,
                claim_state: row.get(4)?,
                expires_at_ms: row.get(5)?,
            })
        } else {
            None
        };
        // Holder visibility is independent of readiness (e.g. blocked work).
        // Compare the decoded timestamp at its full precision as before.
        let holder = if matches!(row.get_ref(6)?, rusqlite::types::ValueRef::Null) {
            None
        } else {
            search_budget::record(connection)?;
            let claim: WorkClaim = serde_json::from_slice(blob(row, 6)?)?;
            if Some(claim.run_id) != work.active_run_id || claim.work_id != id {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "work claim for {id:?} differs from its projection binding"
                )));
            }
            (claim.state == WorkClaimState::Active && claim.expires_at > now).then_some(claim)
        };
        entries[index] = Some(Entry {
            work,
            run,
            holder,
            blockers: Vec::new(),
            prerequisites: Vec::new(),
        });
    }
    entries
        .into_iter()
        .zip(ids)
        .map(|(entry, id)| entry.ok_or(StoreError::WorkNotFound(*id)))
        .collect()
}

fn blockers(connection: &Connection, keys: &str, entries: &mut [Entry]) -> Result<(), StoreError> {
    let mut statement = connection.prepare(
        "SELECT page.key, blocker.blocker_json, blocker.blocker_id
         FROM json_each(?1) page
         CROSS JOIN work_blockers blocker
           ON blocker.work_id = page.value AND blocker.state = 'active'",
    )?;
    let mut rows = statement.query([keys])?;
    while let Some(row) = rows.next()? {
        search_budget::record_row(connection, row)?;
        let entry = &mut entries[page_index(row)?];
        let blocker: WorkBlocker = serde_json::from_slice(blob(row, 1)?)?;
        if blocker.work_id != entry.work.work_id || blocker.blocker_id != row.get::<_, String>(2)? {
            return Err(StoreError::InvalidWorkProjection(format!(
                "active blocker {} differs from its scalar binding",
                blocker.blocker_id
            )));
        }
        entry.blockers.push(blocker);
    }
    Ok(())
}

fn prerequisites(
    connection: &Connection,
    keys: &str,
    entries: &mut [Entry],
) -> Result<(), StoreError> {
    let mut statement = connection.prepare(
        "SELECT page.key, edge.prerequisite_id, prerequisite.lifecycle, replacement.lifecycle
         FROM json_each(?1) page
         CROSS JOIN work_prerequisites edge ON edge.work_id = page.value
         LEFT JOIN work_items prerequisite ON prerequisite.work_id = edge.prerequisite_id
         LEFT JOIN work_items replacement ON replacement.work_id = prerequisite.superseded_by",
    )?;
    let mut rows = statement.query([keys])?;
    while let Some(row) = rows.next()? {
        search_budget::record_row(connection, row)?;
        let entry = &mut entries[page_index(row)?];
        let id = parse_work_id(&row.get::<_, String>(1)?)?;
        let lifecycle = row.get::<_, Option<String>>(2)?.ok_or_else(|| {
            StoreError::InvalidWorkProjection(format!("prerequisite {id:?} is missing"))
        })?;
        let replacement = row.get::<_, Option<String>>(3)?;
        let state = projected_prerequisite_state(&lifecycle, replacement.as_deref(), id)?;
        entry.prerequisites.push((id, state));
    }
    Ok(())
}

//! Canonical event identities for informational task-sync activity projection.

use rusqlite::OptionalExtension;

use super::{Connection, ObjectId, StoreError, WorkEvent, WorkId, decode_canonical_work_event};

#[cfg(test)]
thread_local! {
    pub(in crate::storage) static CANONICAL_EVENT_HISTORY_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static COMPLETION_LIFECYCLE_ROW_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static COMPLETION_LIFECYCLE_BODY_BYTES_READ: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static COMPLETION_LIFECYCLE_LAST_VM_STEPS: std::cell::Cell<i32> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static LIFECYCLE_RETIRED_CHECK_STEPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Original canonical identities with project-feed positions, in project-feed
/// order for one project and work item.
pub(in crate::storage) fn canonical_work_event_records_with_positions_for_item(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Vec<(i64, ObjectId, WorkEvent)>, StoreError> {
    #[cfg(test)]
    CANONICAL_EVENT_HISTORY_READS.with(|count| count.set(count.get().saturating_add(1)));
    let mut statement = connection.prepare(
        "SELECT entry.position, object.object_id, object.canonical_json
         FROM objects object JOIN work_feed_entries entry ON entry.object_id = object.object_id
         WHERE object.object_kind = 'work_event' AND entry.feed_kind = 'project'
           AND entry.feed_id = ?2 AND entry.object_kind = 'work_event' AND entry.work_id = ?1
         ORDER BY entry.position",
    )?;
    statement
        .query_map(
            rusqlite::params![work_id.0.to_string(), project_id.0.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?
        .map(|row| {
            let (position, raw_id, bytes) = row?;
            let id = ObjectId::from_stored(raw_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(raw_id.clone()))?;
            Ok((position, id, decode_canonical_work_event((raw_id, bytes))?))
        })
        .collect()
}

/// Original canonical identities, in the same project-feed order as event reads.
pub(in crate::storage) fn canonical_work_event_records_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(ObjectId, WorkEvent)>, StoreError> {
    #[cfg(test)]
    CANONICAL_EVENT_HISTORY_READS.with(|count| count.set(count.get().saturating_add(1)));
    let mut statement = connection.prepare(
        "SELECT object.object_id, object.canonical_json
         FROM objects object JOIN work_feed_entries entry ON entry.object_id = object.object_id
         WHERE object.object_kind = 'work_event' AND entry.feed_kind = 'project'
           AND entry.object_kind = 'work_event' AND entry.work_id = ?1
         ORDER BY entry.position",
    )?;
    statement
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .map(|row| {
            let stored = row?;
            let id = ObjectId::from_stored(stored.0.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(stored.0.clone()))?;
            Ok((id, decode_canonical_work_event(stored)?))
        })
        .collect()
}

pub(in crate::storage) const COMPLETION_LIFECYCLE_EVENTS_SQL: &str = "SELECT entry.position,
            object.object_id,
            object.canonical_json
     FROM objects AS object INDEXED BY objects_work_event_completion_lifecycle
     JOIN work_feed_entries AS entry
       ON entry.feed_kind = 'project'
      AND entry.feed_id = ?2
      AND entry.object_id = object.object_id
      AND entry.object_kind = 'work_event'
      AND entry.work_id = ?1
     WHERE object.object_kind = 'work_event'
       AND json_extract(object.canonical_json, '$.work_id') = ?1
       AND json_extract(object.canonical_json, '$.transition.kind')
           IN ('completed', 'completion_reported', 'reopened')";

/// Local-feed-driven multi-cycle lifecycle query used when a task has both
/// multiple local completion boundaries (`native_lifecycle_count >= 2`) and
/// retained foreign completion-boundary rows for the same `work_id`, so index
/// work stays bounded by local feed membership rather than foreign history.
pub(in crate::storage) const COMPLETION_LIFECYCLE_EVENTS_LOCAL_FEED_SQL: &str =
    "SELECT entry.position,
            object.object_id,
            object.canonical_json
     FROM work_feed_entries AS entry INDEXED BY work_feed_entries_work_event_item
     JOIN objects AS object
       ON object.object_id = entry.object_id
     WHERE entry.feed_kind = 'project'
       AND entry.feed_id = ?2
       AND entry.work_id = ?1
       AND entry.work_id IS NOT NULL
       AND entry.object_kind = 'work_event'
       AND object.object_kind = 'work_event'
       AND json_extract(object.canonical_json, '$.transition.kind')
           IN ('completed', 'completion_reported', 'reopened')";

/// Initial foreign-tail probe budget above `native_lifecycle_count` when
/// comparing retained foreign lifecycle width (`K + F`) against local
/// project-feed event width (`L`) for multi-cycle items
/// (`native_lifecycle_count >= 2`). Doubling `total_offset` starting at
/// `K + 16` and probing foreign rows at `total_offset - K` forms a geometric
/// series whose total index steps across all rounds stay bounded by
/// `O(min(L, K + F))` with no `K * log(...)` prefix re-traversal and no
/// arbitrary cap where a small foreign tail could trigger a full local scan.
const MIXED_LIFECYCLE_INITIAL_PROBE_BUDGET: i64 = 16;

#[cfg(test)]
fn add_lifecycle_vm_steps(delta: i32) {
    COMPLETION_LIFECYCLE_LAST_VM_STEPS.with(|steps| steps.set(steps.get().saturating_add(delta)));
}

fn probe_exists_at_offset(
    statement: &mut rusqlite::CachedStatement<'_>,
    work_id_str: &str,
    offset: i64,
) -> Result<bool, StoreError> {
    #[cfg(test)]
    let vm_before = statement.get_status(rusqlite::StatementStatus::VmStep);
    let exists: bool =
        statement.query_row(rusqlite::params![work_id_str, offset], |row| row.get(0))?;
    #[cfg(test)]
    add_lifecycle_vm_steps(statement.get_status(rusqlite::StatementStatus::VmStep) - vm_before);
    Ok(exists)
}

fn prefer_local_feed_for_multi_cycle_lifecycle(
    connection: &Connection,
    work_id_str: &str,
    native_lifecycle_count: i64,
) -> Result<bool, StoreError> {
    let mut foreign_probe = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1
             FROM work_task_sync_evidence_imported
                  INDEXED BY work_task_sync_evidence_imported_lifecycle
             WHERE lifecycle_work_id = ?1
             LIMIT 1 OFFSET ?2
         )",
    )?;
    if !probe_exists_at_offset(&mut foreign_probe, work_id_str, 0)? {
        return Ok(false);
    }
    let mut local_probe = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1
             FROM work_feed_entries
                  INDEXED BY work_feed_entries_work_event_item
             WHERE feed_kind = 'project'
               AND work_id = ?1
               AND work_id IS NOT NULL
               AND object_kind = 'work_event'
             LIMIT 1 OFFSET ?2
         )",
    )?;
    let native_lifecycle_count = native_lifecycle_count.max(0);
    let Some(mut total_offset) =
        native_lifecycle_count.checked_add(MIXED_LIFECYCLE_INITIAL_PROBE_BUDGET)
    else {
        return Ok(false);
    };
    loop {
        let foreign_offset = total_offset.saturating_sub(native_lifecycle_count);
        let f_over = probe_exists_at_offset(&mut foreign_probe, work_id_str, foreign_offset)?;
        let l_over = probe_exists_at_offset(&mut local_probe, work_id_str, total_offset)?;
        match (f_over, l_over) {
            (false, true) => return Ok(false),
            (true, false) => return Ok(true),
            (false, false) => {
                // Both sides fit within `total_offset`; compare exact foreign
                // count against local feed width so the narrower index wins.
                let mut count_stmt = connection.prepare_cached(
                    "SELECT COUNT(*) FROM (
                         SELECT 1
                         FROM work_task_sync_evidence_imported
                              INDEXED BY work_task_sync_evidence_imported_lifecycle
                         WHERE lifecycle_work_id = ?1
                         LIMIT ?2
                     )",
                )?;
                #[cfg(test)]
                let vm_before = count_stmt.get_status(rusqlite::StatementStatus::VmStep);
                let exact_foreign: i64 = count_stmt
                    .query_row(rusqlite::params![work_id_str, foreign_offset], |row| {
                        row.get(0)
                    })?;
                #[cfg(test)]
                add_lifecycle_vm_steps(
                    count_stmt.get_status(rusqlite::StatementStatus::VmStep) - vm_before,
                );
                return Ok(!probe_exists_at_offset(
                    &mut local_probe,
                    work_id_str,
                    native_lifecycle_count.saturating_add(exact_foreign),
                )?);
            }
            (true, true) => {
                let Some(next_total_offset) = total_offset.checked_mul(2) else {
                    return Ok(false);
                };
                total_offset = next_total_offset;
            }
        }
    }
}

/// Returns local project-feed completion-boundary events (`completed`,
/// `completion_reported`, `reopened`) ordered by `(position, object_id)`.
///
/// Uses durable `work_completion_episode_bounds` for O(1) 0-event and 1-event
/// fast paths so retained foreign history and unrelated local revisions add no
/// operational work. For multi-cycle items (`native_lifecycle_count >= 2`),
/// uses geometric doubling of `total_offset` across
/// `work_task_sync_evidence_imported_lifecycle` (`total_offset - K`) and
/// `work_feed_entries_work_event_item` (`total_offset`) to select whichever
/// range (`K + F` vs `L`) is narrower in `O(min(L, K + F))` index steps. Full
/// durable-bounds, custody-receipt, and `work_runs` bijection checks run in
/// `doctor` and explicit audit callers
/// (`verify_completion_lifecycle_events_against_durable`).
pub(in crate::storage) fn completion_lifecycle_events_for_item(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Vec<(i64, ObjectId, WorkEvent)>, StoreError> {
    if connection.is_autocommit() {
        let transaction = connection.unchecked_transaction()?;
        let events =
            completion_lifecycle_events_for_item_on_snapshot(&transaction, project_id, work_id)?;
        transaction.commit()?;
        Ok(events)
    } else {
        completion_lifecycle_events_for_item_on_snapshot(connection, project_id, work_id)
    }
}

fn completion_lifecycle_events_for_item_on_snapshot(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Vec<(i64, ObjectId, WorkEvent)>, StoreError> {
    #[cfg(test)]
    COMPLETION_LIFECYCLE_LAST_VM_STEPS.with(|steps| steps.set(0));

    let durable = super::durable_episode_bounds(connection, work_id)?;
    let Some(bounds) = durable.as_ref() else {
        return Ok(Vec::new());
    };
    if bounds.native_lifecycle_count == 0 {
        return Ok(Vec::new());
    }
    if bounds.native_lifecycle_count == 1
        && let Some((position, event_id)) = bounds.latest_lifecycle_head()
    {
        let mut statement = connection.prepare_cached(
            "SELECT canonical_json FROM objects
             WHERE object_id = ?1 AND object_kind = 'work_event'",
        )?;
        #[cfg(test)]
        let vm_before = statement.get_status(rusqlite::StatementStatus::VmStep);
        let bytes: Vec<u8> = statement
            .query_row([event_id.as_str()], |row| row.get(0))
            .optional()?
            .ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "canonical completion lifecycle event body is missing".into(),
                )
            })?;
        #[cfg(test)]
        {
            add_lifecycle_vm_steps(
                statement.get_status(rusqlite::StatementStatus::VmStep) - vm_before,
            );
            COMPLETION_LIFECYCLE_ROW_READS.with(|count| count.set(count.get().saturating_add(1)));
            COMPLETION_LIFECYCLE_BODY_BYTES_READ
                .with(|count| count.set(count.get().saturating_add(bytes.len())));
        }
        let event = decode_canonical_work_event((event_id.as_str().to_owned(), bytes))?;
        return Ok(vec![(position, event_id.clone(), event)]);
    }
    let work_id_str = work_id.0.to_string();
    let use_local_feed = prefer_local_feed_for_multi_cycle_lifecycle(
        connection,
        work_id_str.as_str(),
        bounds.native_lifecycle_count,
    )?;
    let sql = if use_local_feed {
        COMPLETION_LIFECYCLE_EVENTS_LOCAL_FEED_SQL
    } else {
        COMPLETION_LIFECYCLE_EVENTS_SQL
    };
    let mut events = Vec::new();
    {
        let mut statement = connection.prepare_cached(sql)?;
        #[cfg(test)]
        let vm_before = statement.get_status(rusqlite::StatementStatus::VmStep);
        let mut rows = statement.query(rusqlite::params![
            work_id_str.as_str(),
            project_id.0.as_str()
        ])?;
        while let Some(row) = rows.next()? {
            #[cfg(test)]
            COMPLETION_LIFECYCLE_ROW_READS.with(|count| count.set(count.get().saturating_add(1)));
            let position: i64 = row.get(0)?;
            let raw_id: String = row.get(1)?;
            let id = ObjectId::from_stored(raw_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(raw_id.clone()))?;
            let bytes: Vec<u8> = row.get(2)?;
            #[cfg(test)]
            COMPLETION_LIFECYCLE_BODY_BYTES_READ
                .with(|count| count.set(count.get().saturating_add(bytes.len())));
            let event = decode_canonical_work_event((raw_id, bytes))?;
            events.push((position, id, event));
        }
        drop(rows);
        #[cfg(test)]
        add_lifecycle_vm_steps(statement.get_status(rusqlite::StatementStatus::VmStep) - vm_before);
    }
    events.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(events)
}

/// Verifies an already-fetched, position-ordered sequence of completion-boundary
/// events (`completed`, `completion_reported`, `reopened`) against durable
/// `work_completion_episode_bounds`, imported-evidence custody, and durable
/// `work_runs` / `work_restored_records` invariants without re-scanning `objects`.
pub(in crate::storage) fn verify_completion_lifecycle_events_against_durable(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
    events: &[(i64, ObjectId, WorkEvent)],
) -> Result<(), StoreError> {
    for (_, id, event) in events {
        if event.work_id != work_id
            || event.project_id != *project_id
            || !matches!(
                event.transition,
                crate::WorkTransition::Completed { .. }
                    | crate::WorkTransition::CompletionReported { .. }
                    | crate::WorkTransition::Reopened { .. }
            )
        {
            return Err(StoreError::InvalidWorkProjection(
                "canonical completion lifecycle event disagrees with work or project binding"
                    .into(),
            ));
        }
        let has_imported_conflict: bool = connection
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM work_task_sync_evidence_imported
                     WHERE object_id = ?1
                 )",
            )?
            .query_row([id.as_str()], |row| row.get(0))?;
        if has_imported_conflict {
            return Err(StoreError::InvalidWorkProjection(
                "canonical completion lifecycle event conflicts with imported-evidence custody"
                    .into(),
            ));
        }
    }
    let durable = super::durable_episode_bounds(connection, work_id)?;
    let durable_head = durable
        .as_ref()
        .and_then(super::DurableEpisodeBounds::latest_lifecycle_head);
    let observed_head = events.last().map(|(pos, id, _)| (*pos, id));
    if observed_head != durable_head {
        return Err(StoreError::InvalidWorkProjection(
            "completion lifecycle events disagree with durable completion lifecycle head".into(),
        ));
    }
    let durable_native_completed = durable.as_ref().map_or(0, |bounds| bounds.native_completed);
    let observed_native_completed = i64::try_from(
        events
            .iter()
            .filter(|(_, _, event)| {
                matches!(event.transition, crate::WorkTransition::Completed { .. })
            })
            .count(),
    )
    .map_err(|_| StoreError::InvalidWorkProjection("native completion count overflow".into()))?;
    if observed_native_completed != durable_native_completed {
        return Err(StoreError::InvalidWorkProjection(
            "completion lifecycle events disagree with durable native completion count".into(),
        ));
    }
    let durable_native_lifecycle_count = durable
        .as_ref()
        .map_or(0, |bounds| bounds.native_lifecycle_count);
    let observed_native_lifecycle_count = i64::try_from(events.len()).map_err(|_| {
        StoreError::InvalidWorkProjection("native lifecycle event count overflow".into())
    })?;
    if observed_native_lifecycle_count != durable_native_lifecycle_count {
        return Err(StoreError::InvalidWorkProjection(
            "completion lifecycle events disagree with durable completion lifecycle count".into(),
        ));
    }
    if events.is_empty() && durable.is_none() {
        let has_restored: bool = connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM work_restored_records WHERE work_id = ?1)",
            )?
            .query_row([work_id.0.to_string()], |row| row.get(0))?;
        if has_restored {
            return Err(StoreError::InvalidWorkProjection(
                "durable completion episode bounds missing for restored work item".into(),
            ));
        }
    }
    validate_lifecycle_boundary_membership(connection, work_id, durable.as_ref(), events)?;
    Ok(())
}

/// Lightweight projection of a completion-boundary `WorkEvent` carrying only
/// the transition and run/record identifiers needed for boundary membership
/// validation (without retaining embedded `WorkItem` payloads).
pub(in crate::storage) enum LifecycleBoundaryEntry {
    Completed {
        run_id: Option<crate::WorkRunId>,
        seal: ObjectId,
    },
    CompletionReported {
        record: ObjectId,
    },
    Reopened {
        event_run_id: Option<crate::WorkRunId>,
        generation: i64,
        run_id: crate::WorkRunId,
    },
}

impl LifecycleBoundaryEntry {
    pub(in crate::storage) fn from_work_event(event: &WorkEvent) -> Option<Self> {
        match &event.transition {
            crate::WorkTransition::Completed { seal } => Some(Self::Completed {
                run_id: event.run_id,
                seal: seal.clone(),
            }),
            crate::WorkTransition::CompletionReported { record } => {
                Some(Self::CompletionReported {
                    record: record.clone(),
                })
            }
            crate::WorkTransition::Reopened {
                generation, run_id, ..
            } => Some(Self::Reopened {
                event_run_id: event.run_id,
                generation: *generation,
                run_id: *run_id,
            }),
            _ => None,
        }
    }
}

fn validate_lifecycle_boundary_membership(
    connection: &Connection,
    work_id: WorkId,
    durable: Option<&super::DurableEpisodeBounds>,
    events: &[(i64, ObjectId, WorkEvent)],
) -> Result<(), StoreError> {
    let mut entries = Vec::with_capacity(events.len());
    for (_, _, event) in events {
        let Some(entry) = LifecycleBoundaryEntry::from_work_event(event) else {
            return Err(StoreError::InvalidWorkProjection(
                "unexpected non-lifecycle transition in completion lifecycle events".into(),
            ));
        };
        entries.push(entry);
    }
    validate_lifecycle_boundary_entries(connection, work_id, durable, &entries)
}

pub(in crate::storage) fn validate_lifecycle_boundary_entries(
    connection: &Connection,
    work_id: WorkId,
    durable: Option<&super::DurableEpisodeBounds>,
    events: &[LifecycleBoundaryEntry],
) -> Result<(), StoreError> {
    let work_id_str = work_id.0.to_string();
    let run_rows: Vec<(i64, String, String, Option<String>)> = connection
        .prepare_cached(
            "SELECT generation, run_id, state, completion_seal_id
             FROM work_runs
             WHERE work_id = ?1
             ORDER BY generation, run_id",
        )?
        .query_map([work_id_str.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if events.is_empty() {
        if run_rows
            .iter()
            .any(|(_, _, state, seal_id)| state == "completed" || seal_id.is_some())
        {
            return Err(StoreError::InvalidWorkProjection(
                "durable completed run is missing its completed lifecycle boundary".into(),
            ));
        }
        return Ok(());
    }
    let mut runs_by_gen_id =
        std::collections::BTreeMap::<(i64, String), (String, Option<String>)>::new();
    let mut runs_by_id = std::collections::BTreeMap::<String, (i64, String, Option<String>)>::new();
    let mut non_retired_gens = Vec::new();
    for (generation, run_id, state, seal_id) in &run_rows {
        runs_by_gen_id.insert(
            (*generation, run_id.clone()),
            (state.clone(), seal_id.clone()),
        );
        runs_by_id.insert(
            run_id.clone(),
            (*generation, state.clone(), seal_id.clone()),
        );
        if state != "superseded_by_import" {
            non_retired_gens.push(*generation);
        }
    }

    let mut reopened_runs = std::collections::BTreeSet::<(i64, String)>::new();
    let mut completed_run_ids = std::collections::BTreeSet::<String>::new();
    let mut reported_record_ids = std::collections::BTreeSet::<String>::new();
    let mut prev_was_completion = false;
    let mut prev_reopened_run: Option<(i64, String)> = None;
    let mut last_completed_generation: Option<i64> = None;
    for entry in events {
        match entry {
            LifecycleBoundaryEntry::Completed { run_id, seal } => {
                if prev_was_completion {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion lifecycle events are missing an intervening reopen transition"
                            .into(),
                    ));
                }
                let run_id_str = run_id
                    .ok_or_else(|| {
                        StoreError::InvalidWorkProjection(
                            "native completion lifecycle event is missing its run_id".into(),
                        )
                    })?
                    .0
                    .to_string();
                let Some((generation, state, seal_id)) = runs_by_id.get(&run_id_str) else {
                    return Err(StoreError::InvalidWorkProjection(
                        "native completion lifecycle event references an unknown run".into(),
                    ));
                };
                if state != "completed" || seal_id.as_deref() != Some(seal.as_str()) {
                    return Err(StoreError::InvalidWorkProjection(
                        "native completion lifecycle event disagrees with durable completed run"
                            .into(),
                    ));
                }
                if let Some((reopened_gen, reopened_run_id)) = &prev_reopened_run {
                    let reopened_retired = runs_by_id
                        .get(reopened_run_id)
                        .is_some_and(|(_, st, _)| st == "superseded_by_import");
                    if reopened_retired {
                        let next_non_retired = non_retired_gens.partition_point(|&g| {
                            #[cfg(test)]
                            LIFECYCLE_RETIRED_CHECK_STEPS
                                .with(|count| count.set(count.get().saturating_add(1)));
                            g <= *reopened_gen
                        });
                        let has_intervening_non_retired = non_retired_gens
                            .get(next_non_retired)
                            .is_some_and(|&g| g < *generation);
                        if *generation <= *reopened_gen || has_intervening_non_retired {
                            return Err(StoreError::InvalidWorkProjection(
                                "native completion lifecycle event disagrees with reopened run generation"
                                    .into(),
                            ));
                        }
                    } else if *generation != *reopened_gen || run_id_str != *reopened_run_id {
                        return Err(StoreError::InvalidWorkProjection(
                            "native completion lifecycle event disagrees with reopened run".into(),
                        ));
                    }
                }
                if last_completed_generation.is_some_and(|prev| *generation <= prev) {
                    return Err(StoreError::InvalidWorkProjection(
                        "native completion lifecycle events do not advance run generation".into(),
                    ));
                }
                if !completed_run_ids.insert(run_id_str) {
                    return Err(StoreError::InvalidWorkProjection(
                        "duplicate native completion lifecycle event for run".into(),
                    ));
                }
                last_completed_generation = Some(*generation);
                prev_was_completion = true;
                prev_reopened_run = None;
            }
            LifecycleBoundaryEntry::CompletionReported { record } => {
                if prev_was_completion {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion lifecycle events are missing an intervening reopen transition"
                            .into(),
                    ));
                }
                if !reported_record_ids.insert(record.as_str().to_owned()) {
                    return Err(StoreError::InvalidWorkProjection(
                        "duplicate completion_reported lifecycle boundary for restored record"
                            .into(),
                    ));
                }
                let Some(bounds) = durable.filter(|bounds| bounds.has_restored) else {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion_reported lifecycle boundary has no restored records".into(),
                    ));
                };
                let restored_row: Option<(String, i64)> = connection
                    .prepare_cached(
                        "SELECT work_id, generation_index
                         FROM work_restored_records
                         WHERE record_id = ?1",
                    )?
                    .query_row([record.as_str()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })
                    .optional()?;
                let Some((row_work_id, row_gen)) = restored_row else {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion_reported lifecycle boundary references an unknown restored record"
                            .into(),
                    ));
                };
                if row_work_id != work_id_str {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion_reported lifecycle boundary references another work item's restored record"
                            .into(),
                    ));
                }
                if row_gen < bounds.inherited_restored_count {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion_reported lifecycle boundary references an inherited restored record"
                            .into(),
                    ));
                }
                prev_was_completion = true;
                prev_reopened_run = None;
            }
            LifecycleBoundaryEntry::Reopened {
                event_run_id,
                generation,
                run_id,
            } => {
                if *event_run_id != Some(*run_id) {
                    return Err(StoreError::InvalidWorkProjection(
                        "reopened lifecycle event disagrees with its transition run_id".into(),
                    ));
                }
                let run_id_str = run_id.0.to_string();
                let key = (*generation, run_id_str.clone());
                if !runs_by_gen_id.contains_key(&key) {
                    return Err(StoreError::InvalidWorkProjection(
                        "reopened lifecycle event disagrees with durable work_runs".into(),
                    ));
                }
                if !reopened_runs.insert(key) {
                    return Err(StoreError::InvalidWorkProjection(
                        "duplicate reopened lifecycle event for run generation".into(),
                    ));
                }
                if let Some((prev_gen, prev_run_id)) = &prev_reopened_run {
                    let prev_retired = runs_by_id
                        .get(prev_run_id)
                        .is_some_and(|(_, state, _)| state == "superseded_by_import");
                    if !prev_retired || *generation <= *prev_gen {
                        return Err(StoreError::InvalidWorkProjection(
                            "consecutive reopened lifecycle events without intervening completion or import retirement"
                                .into(),
                        ));
                    }
                }
                prev_was_completion = false;
                prev_reopened_run = Some((*generation, run_id_str));
            }
        }
    }

    for (_, run_id, state, seal_id) in &run_rows {
        if (state == "completed" || seal_id.is_some()) && !completed_run_ids.contains(run_id) {
            return Err(StoreError::InvalidWorkProjection(
                "durable completed run is missing its completed lifecycle boundary".into(),
            ));
        }
    }

    let has_restored = durable.is_some_and(|bounds| bounds.has_restored);
    if let Some(LifecycleBoundaryEntry::Reopened { generation, .. }) = events.first()
        && *generation >= 2
        && !has_restored
    {
        let gen1_retired = run_rows
            .iter()
            .any(|(gen_idx, _, state, _)| *gen_idx == 1 && state == "superseded_by_import");
        if !gen1_retired {
            return Err(StoreError::InvalidWorkProjection(
                "reopened lifecycle boundary is missing its preceding completion boundary".into(),
            ));
        }
    }

    Ok(())
}

/// Fetches only the newest local completion-boundary event (`completed`,
/// `completion_reported`, or `reopened`) along with its project-feed position
/// in O(1) directly from durable `work_completion_episode_bounds`, without
/// scanning retained foreign lifecycle events or unrelated local revisions.
/// Exhaustive durable-vs-rebuildable parity and feed checks stay in `doctor`.
pub(in crate::storage) fn latest_completion_lifecycle_event_with_position_for_item(
    connection: &Connection,
    _project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Option<(i64, WorkEvent)>, StoreError> {
    let durable = super::durable_episode_bounds(connection, work_id)?;
    let Some((position, event_id)) = durable
        .as_ref()
        .and_then(super::DurableEpisodeBounds::latest_lifecycle_head)
    else {
        return Ok(None);
    };

    #[cfg(test)]
    COMPLETION_LIFECYCLE_ROW_READS.with(|count| count.set(count.get().saturating_add(1)));

    let Some(bytes): Option<Vec<u8>> = connection
        .prepare_cached(
            "SELECT canonical_json FROM objects
             WHERE object_id = ?1 AND object_kind = 'work_event'",
        )?
        .query_row([event_id.as_str()], |row| row.get(0))
        .optional()?
    else {
        return Err(StoreError::InvalidWorkProjection(
            "durable completion lifecycle event object is missing".into(),
        ));
    };
    let event = decode_canonical_work_event((event_id.as_str().to_owned(), bytes))?;
    Ok(Some((position, event)))
}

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
            CASE
                WHEN entry.position IS NOT NULL AND foreign_record.admission_id IS NULL THEN object.canonical_json
                ELSE NULL
            END,
            foreign_record.admission_id
     FROM objects AS object INDEXED BY objects_work_event_completion_lifecycle
     LEFT JOIN work_feed_entries AS entry
       ON entry.feed_kind = 'project'
      AND entry.feed_id = ?2
      AND entry.object_id = object.object_id
      AND entry.object_kind = 'work_event'
      AND entry.work_id = ?1
     LEFT JOIN work_task_sync_evidence_imported AS foreign_record
       ON foreign_record.object_id = object.object_id
     WHERE object.object_kind = 'work_event'
       AND json_extract(object.canonical_json, '$.work_id') = ?1
       AND json_extract(object.canonical_json, '$.transition.kind')
           IN ('completed', 'completion_reported', 'reopened')";

/// Only completion-boundary events (`completed`, `completion_reported`, `reopened`)
/// with their project-feed positions, indexed strictly on those transition kinds so
/// unrelated `Revised` / claim / checkpoint events are never scanned.
///
/// Fails closed if any canonical completion lifecycle event:
/// - has both a native project-feed entry and an imported-evidence custody row,
/// - has neither a native project-feed entry nor a verified imported-evidence
///   admission receipt,
/// - carries an imported-evidence custody row whose immutable admission receipt
///   does not list the event,
/// - decodes with a `work_id`, `project_id`, or transition kind that disagrees
///   with the selected project feed and completion-lifecycle set,
/// - disagrees at the tail, in observed `Completed` count, or in total local
///   completion-lifecycle event count with durable `work_completion_episode_bounds`, or
/// - breaks completion/reopen lifecycle boundary invariants against durable
///   `work_runs` (completed run state, seal binding, reopened-run binding, and
///   1-to-1 bijection with completed runs) or `work_restored_records`
///   (`CompletionReported` record identity and inherited/local boundary).
pub(in crate::storage) const COMPLETION_LIFECYCLE_FOREIGN_BY_ADMISSION_SQL: &str =
    "SELECT foreign_record.admission_id,
            foreign_record.object_id
     FROM work_task_sync_evidence_imported AS foreign_record
          INDEXED BY work_task_sync_evidence_imported_lifecycle
     CROSS JOIN objects AS object
       ON object.object_id = foreign_record.object_id
     LEFT JOIN work_feed_entries AS entry
       ON entry.feed_kind = 'project'
      AND entry.feed_id = ?2
      AND entry.object_id = foreign_record.object_id
      AND entry.object_kind = 'work_event'
      AND entry.work_id = ?1
     WHERE foreign_record.lifecycle_work_id = ?1
       AND object.object_kind = 'work_event'
       AND json_extract(object.canonical_json, '$.work_id') = ?1
       AND json_extract(object.canonical_json, '$.transition.kind')
           IN ('completed', 'completion_reported', 'reopened')
       AND entry.position IS NULL
     ORDER BY foreign_record.admission_id, foreign_record.object_id";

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
    let work_id_str = work_id.0.to_string();
    let mut admission_cache = super::super::task_sync::evidence::BoundedAdmissionCache::default();
    let mut pending_by_admission: std::collections::BTreeMap<String, Vec<ObjectId>> =
        std::collections::BTreeMap::new();
    let mut pending_count = 0usize;
    let mut foreign_row_count = 0usize;
    let mut needs_receipt_ordered_pass = false;
    let mut events = Vec::new();
    {
        let mut statement = connection.prepare_cached(COMPLETION_LIFECYCLE_EVENTS_SQL)?;
        let mut rows = statement.query(rusqlite::params![
            work_id_str.as_str(),
            project_id.0.as_str()
        ])?;
        while let Some(row) = rows.next()? {
            #[cfg(test)]
            COMPLETION_LIFECYCLE_ROW_READS.with(|count| count.set(count.get().saturating_add(1)));
            let position: Option<i64> = row.get(0)?;
            let raw_id: String = row.get(1)?;
            let admission_id: Option<String> = row.get(3)?;
            let id = ObjectId::from_stored(raw_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(raw_id.clone()))?;
            match (position, admission_id) {
                (Some(_), Some(_)) => {
                    return Err(StoreError::InvalidWorkProjection(
                        "canonical completion lifecycle event conflicts with imported-evidence custody"
                            .into(),
                    ));
                }
                (None, None) => {
                    return Err(StoreError::InvalidWorkProjection(
                        "canonical completion lifecycle event is missing its project-feed entry"
                            .into(),
                    ));
                }
                (None, Some(admission_id)) => {
                    foreign_row_count = foreign_row_count.saturating_add(1);
                    if needs_receipt_ordered_pass {
                        continue;
                    }
                    if !super::super::task_sync::evidence::verify_imported_custody_if_cached(
                        connection,
                        &id,
                        &admission_id,
                        &admission_cache,
                    )? {
                        if pending_count
                            >= super::super::task_sync::evidence::EVIDENCE_ADMISSION_CACHE_MEMBER_CAP
                        {
                            // More than one full cache window of uncached foreign rows: stream
                            // through the task-scoped receipt-ordered index in the same SQLite
                            // snapshot (zero SQLite sort, bounded Rust batch) and cross-check the
                            // exact row count against Pass 1 so a damaged index fails closed.
                            pending_by_admission.clear();
                            pending_count = 0;
                            needs_receipt_ordered_pass = true;
                            continue;
                        }
                        pending_by_admission
                            .entry(admission_id)
                            .or_default()
                            .push(id);
                        pending_count = pending_count.saturating_add(1);
                    }
                }
                (Some(position), None) => {
                    let bytes: Vec<u8> = row.get::<_, Option<Vec<u8>>>(2)?.ok_or_else(|| {
                        StoreError::InvalidWorkProjection(
                            "canonical completion lifecycle event body is missing".into(),
                        )
                    })?;
                    #[cfg(test)]
                    COMPLETION_LIFECYCLE_BODY_BYTES_READ
                        .with(|count| count.set(count.get().saturating_add(bytes.len())));
                    let event = decode_canonical_work_event((raw_id, bytes))?;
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
                    events.push((position, id, event));
                }
            }
        }
    }
    if needs_receipt_ordered_pass {
        let mut stmt = connection.prepare_cached(COMPLETION_LIFECYCLE_FOREIGN_BY_ADMISSION_SQL)?;
        let mut rows = stmt.query(rusqlite::params![
            work_id_str.as_str(),
            project_id.0.as_str()
        ])?;
        let mut current_admission: Option<String> = None;
        let mut current_ids: Vec<ObjectId> = Vec::new();
        let mut pass2_row_count = 0usize;
        while let Some(row) = rows.next()? {
            pass2_row_count = pass2_row_count.saturating_add(1);
            let adm_id: String = row.get(0)?;
            let raw_id: String = row.get(1)?;
            let id = ObjectId::from_stored(raw_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
            if current_admission.as_deref() != Some(adm_id.as_str()) {
                if let Some(prev_adm) = current_admission.take()
                    && !current_ids.is_empty()
                {
                    super::super::task_sync::evidence::verify_imported_custody_admission_batch(
                        connection,
                        &prev_adm,
                        &current_ids,
                        &mut admission_cache,
                    )?;
                    current_ids.clear();
                }
                current_admission = Some(adm_id);
            }
            current_ids.push(id);
            if current_ids.len()
                >= super::super::task_sync::evidence::EVIDENCE_ADMISSION_CACHE_MEMBER_CAP
                && let Some(cur_adm) = current_admission.as_deref()
            {
                super::super::task_sync::evidence::verify_imported_custody_admission_batch(
                    connection,
                    cur_adm,
                    &current_ids,
                    &mut admission_cache,
                )?;
                current_ids.clear();
            }
        }
        if let Some(last_adm) = current_admission
            && !current_ids.is_empty()
        {
            super::super::task_sync::evidence::verify_imported_custody_admission_batch(
                connection,
                &last_adm,
                &current_ids,
                &mut admission_cache,
            )?;
        }
        if pass2_row_count != foreign_row_count {
            return Err(StoreError::InvalidWorkProjection(
                "imported-evidence custody lifecycle index disagrees with canonical completion lifecycle events"
                    .into(),
            ));
        }
    } else if pending_count > 0 {
        for (adm_id, ids) in pending_by_admission {
            super::super::task_sync::evidence::verify_imported_custody_admission_batch(
                connection,
                &adm_id,
                &ids,
                &mut admission_cache,
            )?;
        }
    }
    events.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    verify_completion_lifecycle_events_against_durable(connection, project_id, work_id, &events)?;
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
/// in O(1) via durable `work_completion_episode_bounds`, without scanning
/// retained foreign lifecycle events or unrelated local revisions.
///
/// Independently verifies project-feed membership, absence of imported-evidence
/// custody conflict, `work_native_completion_counts` parity, and
/// `work_items.latest_event_id` agreement, failing closed on any discrepancy.
pub(in crate::storage) fn latest_completion_lifecycle_event_with_position_for_item(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Option<(i64, WorkEvent)>, StoreError> {
    let work_id_str = work_id.0.to_string();
    let durable = super::durable_episode_bounds(connection, work_id)?;
    let durable_native_completed = durable.as_ref().map_or(0, |bounds| bounds.native_completed);
    let durable_native_lifecycle_count = durable
        .as_ref()
        .map_or(0, |bounds| bounds.native_lifecycle_count);
    let durable_head = durable
        .as_ref()
        .and_then(super::DurableEpisodeBounds::latest_lifecycle_head);
    let projected_row: Option<(i64, i64, Option<i64>, Option<String>)> = connection
        .prepare_cached(
            "SELECT native_completed, native_lifecycle_count,
                    latest_lifecycle_position, latest_lifecycle_event_id
             FROM work_native_completion_counts
             WHERE work_id = ?1",
        )?
        .query_row([work_id_str.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?;
    let (projected_native_completed, projected_native_lifecycle_count, projected_head) =
        match projected_row {
            Some((count, lifecycle_count, Some(pos), Some(raw_id))) => {
                let id = ObjectId::from_stored(raw_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
                (count, lifecycle_count, Some((pos, id)))
            }
            Some((count, lifecycle_count, None, None)) => (count, lifecycle_count, None),
            Some(_) => {
                return Err(StoreError::InvalidWorkProjection(
                    "rebuildable completion lifecycle head is partially populated".into(),
                ));
            }
            None => (0, 0, None),
        };
    if durable_native_completed != projected_native_completed {
        return Err(StoreError::InvalidWorkProjection(
            "durable native completion count disagrees with rebuildable native completion count"
                .into(),
        ));
    }
    if durable_native_lifecycle_count != projected_native_lifecycle_count {
        return Err(StoreError::InvalidWorkProjection(
            "durable completion lifecycle count disagrees with rebuildable completion lifecycle count"
                .into(),
        ));
    }
    if durable_head != projected_head.as_ref().map(|(pos, id)| (*pos, id)) {
        return Err(StoreError::InvalidWorkProjection(
            "durable completion lifecycle head disagrees with rebuildable completion lifecycle head"
                .into(),
        ));
    }
    let item_latest_event_id: Option<String> = connection
        .prepare_cached("SELECT latest_event_id FROM work_items WHERE work_id = ?1")?
        .query_row([work_id_str.as_str()], |row| row.get(0))
        .optional()?
        .flatten();
    if let Some(head_id) = item_latest_event_id.as_deref()
        && durable_head.map(|(_, id)| id.as_str()) != Some(head_id)
    {
        let head_is_lifecycle: bool = connection
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM objects
                     WHERE object_id = ?1
                       AND object_kind = 'work_event'
                       AND json_extract(canonical_json, '$.transition.kind')
                           IN ('completed', 'completion_reported', 'reopened')
                 )",
            )?
            .query_row([head_id], |row| row.get(0))?;
        if head_is_lifecycle {
            return Err(StoreError::InvalidWorkProjection(
                "durable completion lifecycle head disagrees with work item latest event".into(),
            ));
        }
    }
    let Some((position, event_id)) = durable_head else {
        if durable.is_none() {
            let has_restored: bool = connection
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM work_restored_records WHERE work_id = ?1)",
                )?
                .query_row([work_id_str.as_str()], |row| row.get(0))?;
            if has_restored {
                return Err(StoreError::InvalidWorkProjection(
                    "durable completion episode bounds missing for restored work item".into(),
                ));
            }
        }
        return Ok(None);
    };

    #[cfg(test)]
    COMPLETION_LIFECYCLE_ROW_READS.with(|count| count.set(count.get().saturating_add(1)));

    let has_feed_entry: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_feed_entries
                 WHERE feed_kind = 'project'
                   AND feed_id = ?1
                   AND position = ?2
                   AND object_kind = 'work_event'
                   AND object_id = ?3
                   AND work_id = ?4
             )",
        )?
        .query_row(
            rusqlite::params![
                project_id.0.as_str(),
                position,
                event_id.as_str(),
                work_id_str.as_str()
            ],
            |row| row.get(0),
        )?;
    if !has_feed_entry {
        return Err(StoreError::InvalidWorkProjection(
            "canonical completion lifecycle event is missing its project-feed entry".into(),
        ));
    }
    let has_imported_conflict: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_evidence_imported
                 WHERE object_id = ?1
             )",
        )?
        .query_row([event_id.as_str()], |row| row.get(0))?;
    if has_imported_conflict {
        return Err(StoreError::InvalidWorkProjection(
            "canonical completion lifecycle event conflicts with imported-evidence custody".into(),
        ));
    }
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
    if event.work_id != work_id
        || event.project_id != *project_id
        || !matches!(
            event.transition,
            crate::domain::WorkTransition::Completed { .. }
                | crate::domain::WorkTransition::CompletionReported { .. }
                | crate::domain::WorkTransition::Reopened { .. }
        )
    {
        return Err(StoreError::InvalidWorkProjection(
            "durable completion lifecycle event disagrees with canonical work event".into(),
        ));
    }
    Ok(Some((position, event)))
}

/// Fetches only the newest local completion-boundary event (`completed`,
/// `completion_reported`, or `reopened`) in O(1) via durable
/// `work_completion_episode_bounds`, without decoding prior lifecycle history
/// or scanning retained foreign events.
pub(in crate::storage) fn latest_completion_lifecycle_event_for_item(
    connection: &Connection,
    project_id: &crate::ProjectId,
    work_id: WorkId,
) -> Result<Option<WorkEvent>, StoreError> {
    Ok(
        latest_completion_lifecycle_event_with_position_for_item(connection, project_id, work_id)?
            .map(|(_, event)| event),
    )
}

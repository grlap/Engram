//! Restored work history, completion classification, and evidence readers.

use super::{
    Connection, ObjectId, OptionalExtension, RestoredRecord, RestoredWorkEvidence, StoreError,
    WorkId, WorkItem, WorkLifecycle, load_typed_work_object, params,
};

#[cfg(test)]
thread_local! {
    pub(in crate::storage) static RESTORED_RECORD_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Cumulative rebuildable episode statistics stored on `work_restored_records`.
///
/// Tracking both the maximum explicit `completion_episode` tag across
/// generations `0..=g` (`max_explicit_episode`) and the cumulative count of
/// untagged episode-creating entries across `0..=g` (`untagged_episode_slots`)
/// yields an exact O(1) strict upper bound `(max_explicit + 1) + untagged` even
/// when a later generation carries an explicit tag that displaces an earlier
/// generation's untagged ordinal during canonical replay. When that bound would
/// exceed `MAX_COMPLETION_EPISODE_ORDINAL` (or overflow `i64`), both columns
/// normalize to `None` (`Saturated`), signalling the allocator to run the
/// canonical replay fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::storage) struct RestoredEpisodeStats {
    pub max_explicit_episode: Option<i64>,
    pub untagged_episode_slots: Option<i64>,
}

impl RestoredEpisodeStats {
    pub(in crate::storage) const fn initial() -> Self {
        Self {
            max_explicit_episode: None,
            untagged_episode_slots: Some(0),
        }
    }

    pub(in crate::storage) const fn saturated() -> Self {
        Self {
            max_explicit_episode: None,
            untagged_episode_slots: None,
        }
    }

    pub(in crate::storage) fn bound(self) -> Option<i64> {
        let untagged = self.untagged_episode_slots?;
        if untagged < 0 {
            return None;
        }
        let after_explicit = match self.max_explicit_episode {
            Some(max_ep) if max_ep >= 0 => max_ep.checked_add(1)?,
            Some(_) => return None,
            None => 0,
        };
        let bound = after_explicit.checked_add(untagged)?;
        let max_ordinal =
            i64::try_from(crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL).ok()?;
        (bound <= max_ordinal).then_some(bound)
    }
}

/// Computes cumulative `(max_explicit_episode, untagged_episode_slots)` through
/// `record` from the preceding generation's statistics.
pub(in crate::storage) fn next_restored_episode_stats(
    prev: RestoredEpisodeStats,
    record: &RestoredRecord,
) -> RestoredEpisodeStats {
    let Some(prev_untagged) = prev.untagged_episode_slots else {
        return RestoredEpisodeStats::saturated();
    };
    let Ok(max_ordinal) = i64::try_from(crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL)
    else {
        return RestoredEpisodeStats::saturated();
    };
    let explicit_max = record
        .history
        .completion
        .as_ref()
        .and_then(|c| c.completion_episode)
        .into_iter()
        .chain(
            record
                .history
                .events
                .iter()
                .filter_map(|event| event.completion_episode),
        )
        .max();
    let max_explicit_episode = match explicit_max {
        Some(ep) => {
            let Ok(ep_i64) = i64::try_from(ep) else {
                return RestoredEpisodeStats::saturated();
            };
            if ep_i64 > max_ordinal {
                return RestoredEpisodeStats::saturated();
            }
            Some(prev.max_explicit_episode.map_or(ep_i64, |m| m.max(ep_i64)))
        }
        None => prev.max_explicit_episode,
    };
    let record_untagged = usize::from(
        record
            .history
            .completion
            .as_ref()
            .is_some_and(|c| c.completion_episode.is_none()),
    ) + record
        .history
        .events
        .iter()
        .filter(|event| {
            event.completion_episode.is_none()
                && (event.kind == "completed" || event.kind == "shared_completion_text")
        })
        .count();
    let Some(untagged_episode_slots) = i64::try_from(record_untagged)
        .ok()
        .and_then(|s| prev_untagged.checked_add(s))
    else {
        return RestoredEpisodeStats::saturated();
    };
    let stats = RestoredEpisodeStats {
        max_explicit_episode,
        untagged_episode_slots: Some(untagged_episode_slots),
    };
    if stats.bound().is_none() {
        return RestoredEpisodeStats::saturated();
    }
    stats
}

/// O(1) projection summary of the newest `work_restored_records` episode bound
/// for one work item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::storage) enum RestoredNextFreeEpisode {
    /// No `work_restored_records` rows exist for the item.
    NoRecords,
    /// Rows exist, but the newest row's cumulative episode bound is saturated.
    Saturated,
    /// Rows exist and every prior restored completion/episode tag is `< bound`.
    Next(i64),
}

/// Reads the newest `work_restored_records` cumulative episode statistics in
/// O(1) via the `(work_id, generation_index)` primary key.
#[cfg(test)]
pub(in crate::storage) fn latest_restored_episode_stats(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<RestoredEpisodeStats>, StoreError> {
    connection
        .prepare_cached(
            "SELECT max_explicit_episode, untagged_episode_slots
             FROM work_restored_records
             WHERE work_id = ?1
             ORDER BY generation_index DESC
             LIMIT 1",
        )?
        .query_row([work_id.0.to_string()], |row| {
            Ok(RestoredEpisodeStats {
                max_explicit_episode: row.get(0)?,
                untagged_episode_slots: row.get(1)?,
            })
        })
        .optional()
        .map_err(Into::into)
}

/// Reads the newest `work_restored_records` episode bound in O(1) via the
/// `(work_id, generation_index)` primary key.
#[cfg(test)]
pub(in crate::storage) fn latest_restored_next_free_episode(
    connection: &Connection,
    work_id: WorkId,
) -> Result<RestoredNextFreeEpisode, StoreError> {
    Ok(match latest_restored_episode_stats(connection, work_id)? {
        None => RestoredNextFreeEpisode::NoRecords,
        Some(stats) => match stats.bound() {
            None => RestoredNextFreeEpisode::Saturated,
            Some(bound) => RestoredNextFreeEpisode::Next(bound),
        },
    })
}

/// Authoritative durable completion-episode bounds, latest restored-record
/// head, cumulative restored note total, and latest local completion-lifecycle
/// event pointer stored in `work_completion_episode_bounds` and maintained in
/// the same write transaction as every restored-record insert and lifecycle
/// event append.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::storage) struct DurableEpisodeBounds {
    pub has_restored: bool,
    pub inherited_restored_count: i64,
    pub latest_restored_generation: Option<i64>,
    pub latest_restored_record_id: Option<ObjectId>,
    pub restored: Option<RestoredEpisodeStats>,
    pub restored_note_total: i64,
    pub native_completed: i64,
    pub native_lifecycle_count: i64,
    pub latest_lifecycle_position: Option<i64>,
    pub latest_lifecycle_event_id: Option<ObjectId>,
}

impl DurableEpisodeBounds {
    pub(in crate::storage) fn latest_restored_head(&self) -> Option<(i64, &ObjectId)> {
        if !self.has_restored {
            return None;
        }
        Some((
            self.latest_restored_generation?,
            self.latest_restored_record_id.as_ref()?,
        ))
    }

    pub(in crate::storage) fn latest_lifecycle_head(&self) -> Option<(i64, &ObjectId)> {
        Some((
            self.latest_lifecycle_position?,
            self.latest_lifecycle_event_id.as_ref()?,
        ))
    }
}

pub(in crate::storage) fn durable_episode_bounds(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<DurableEpisodeBounds>, StoreError> {
    let row = connection
        .prepare_cached(
            "SELECT has_restored, inherited_restored_count,
                    latest_restored_generation, latest_restored_record_id,
                    max_explicit_episode, untagged_episode_slots, restored_note_total,
                    native_completed, native_lifecycle_count,
                    latest_lifecycle_position, latest_lifecycle_event_id
             FROM work_completion_episode_bounds
             WHERE work_id = ?1",
        )?
        .query_row([work_id.0.to_string()], |row| {
            Ok((
                row.get::<_, i64>(0)? != 0,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })
        .optional()?;
    row.map(
        |(
            has_restored,
            inherited_restored_count,
            latest_restored_generation,
            raw_record_id,
            max_explicit_episode,
            untagged_episode_slots,
            restored_note_total,
            native_completed,
            native_lifecycle_count,
            latest_lifecycle_position,
            raw_lifecycle_event_id,
        )| {
            let latest_restored_record_id = raw_record_id
                .map(|raw| {
                    ObjectId::from_stored(raw.clone()).ok_or(StoreError::InvalidStoredKey(raw))
                })
                .transpose()?;
            let latest_lifecycle_event_id = raw_lifecycle_event_id
                .map(|raw| {
                    ObjectId::from_stored(raw.clone()).ok_or(StoreError::InvalidStoredKey(raw))
                })
                .transpose()?;
            let restored = has_restored.then_some(RestoredEpisodeStats {
                max_explicit_episode,
                untagged_episode_slots,
            });
            Ok(DurableEpisodeBounds {
                has_restored,
                inherited_restored_count,
                latest_restored_generation,
                latest_restored_record_id,
                restored,
                restored_note_total,
                native_completed,
                native_lifecycle_count,
                latest_lifecycle_position,
                latest_lifecycle_event_id,
            })
        },
    )
    .transpose()
}

pub(in crate::storage) fn upsert_durable_restored_episode_bounds(
    connection: &Connection,
    work_id: WorkId,
    generation_index: usize,
    record_id: &ObjectId,
    stats: RestoredEpisodeStats,
    added_note_count: usize,
    added_inherited_count: usize,
) -> Result<(), StoreError> {
    let generation_i64 = i64::try_from(generation_index).map_err(|_| {
        StoreError::InvalidWorkProjection("restored generation exceeds SQLite range".into())
    })?;
    let added_notes_i64 = i64::try_from(added_note_count).map_err(|_| {
        StoreError::InvalidWorkProjection("restored note count exceeds SQLite range".into())
    })?;
    let added_inherited_i64 = i64::try_from(added_inherited_count).map_err(|_| {
        StoreError::InvalidWorkProjection("inherited restored count exceeds SQLite range".into())
    })?;
    connection.execute(
        "INSERT INTO work_completion_episode_bounds
             (work_id, has_restored, inherited_restored_count,
              latest_restored_generation, latest_restored_record_id,
              max_explicit_episode, untagged_episode_slots, restored_note_total,
              native_completed, native_lifecycle_count,
              latest_lifecycle_position, latest_lifecycle_event_id)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL, NULL)
         ON CONFLICT(work_id) DO UPDATE SET
             has_restored = 1,
             inherited_restored_count = inherited_restored_count + excluded.inherited_restored_count,
             latest_restored_generation = excluded.latest_restored_generation,
             latest_restored_record_id = excluded.latest_restored_record_id,
             max_explicit_episode = excluded.max_explicit_episode,
             untagged_episode_slots = excluded.untagged_episode_slots,
             restored_note_total = restored_note_total + excluded.restored_note_total",
        params![
            work_id.0.to_string(),
            added_inherited_i64,
            generation_i64,
            record_id.as_str(),
            stats.max_explicit_episode,
            stats.untagged_episode_slots,
            added_notes_i64,
        ],
    )?;
    Ok(())
}

pub(in crate::storage) fn record_durable_latest_lifecycle_event(
    connection: &Connection,
    work_id: WorkId,
    project_position: i64,
    event_id: &ObjectId,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO work_completion_episode_bounds
             (work_id, has_restored, inherited_restored_count,
              latest_restored_generation, latest_restored_record_id,
              max_explicit_episode, untagged_episode_slots, restored_note_total,
              native_completed, native_lifecycle_count,
              latest_lifecycle_position, latest_lifecycle_event_id)
         VALUES (?1, 0, 0, NULL, NULL, NULL, NULL, 0, 0, 1, ?2, ?3)
         ON CONFLICT(work_id) DO UPDATE SET
             native_lifecycle_count = native_lifecycle_count + 1,
             latest_lifecycle_position = excluded.latest_lifecycle_position,
             latest_lifecycle_event_id = excluded.latest_lifecycle_event_id",
        params![work_id.0.to_string(), project_position, event_id.as_str()],
    )?;
    Ok(())
}

pub(in crate::storage) fn record_projected_latest_lifecycle_event(
    connection: &Connection,
    work_id: WorkId,
    project_position: i64,
    event_id: &ObjectId,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO work_native_completion_counts
             (work_id, native_completed, native_lifecycle_count,
              latest_lifecycle_position, latest_lifecycle_event_id)
         VALUES (?1, 0, 1, ?2, ?3)
         ON CONFLICT(work_id) DO UPDATE SET
             native_lifecycle_count = native_lifecycle_count + 1,
             latest_lifecycle_position = excluded.latest_lifecycle_position,
             latest_lifecycle_event_id = excluded.latest_lifecycle_event_id",
        params![work_id.0.to_string(), project_position, event_id.as_str()],
    )?;
    Ok(())
}

pub(in crate::storage) fn increment_durable_native_completion_bound(
    connection: &Connection,
    work_id: WorkId,
) -> Result<(), StoreError> {
    let changed = connection.execute(
        "UPDATE work_completion_episode_bounds
         SET native_completed = native_completed + 1
         WHERE work_id = ?1",
        [work_id.0.to_string()],
    )?;
    if changed != 1 {
        return Err(StoreError::InvalidWorkProjection(
            "durable completion episode bounds missing lifecycle row for native completion".into(),
        ));
    }
    Ok(())
}

/// Backfills durable `work_completion_episode_bounds` from canonical
/// `work_restored_record`, `work_event`, `work_feed_entries`, and
/// `task_sync_evidence_admission` records during explicit pre-fence
/// `engram migration import`, without relying on unbuilt rebuildable
/// projections.
pub(in crate::storage) fn backfill_completion_episode_bounds_on(
    connection: &Connection,
) -> Result<u64, StoreError> {
    #[derive(Default)]
    struct BackfillBound {
        restored: Option<(i64, i64, ObjectId, RestoredEpisodeStats, i64)>,
        native_completed: i64,
        native_lifecycle_count: i64,
        latest_lifecycle: Option<(i64, ObjectId)>,
    }
    struct WorkRestoredFold {
        work_id: WorkId,
        expected_gen: usize,
        stats: RestoredEpisodeStats,
        note_total: i64,
        inherited_count: i64,
        saw_local: bool,
        latest_head: Option<(i64, ObjectId)>,
    }

    let imported_ids =
        super::super::task_sync::evidence::canonical_imported_object_ids_on(connection)?;
    let mut bounds = std::collections::BTreeMap::<WorkId, BackfillBound>::new();
    let mut reported_record_ids = std::collections::HashSet::<String>::new();

    let mut lifecycle_stmt = connection.prepare(
        "SELECT object.object_id,
                json_extract(object.canonical_json, '$.work_id'),
                json_extract(object.canonical_json, '$.transition.kind'),
                json_extract(object.canonical_json, '$.transition.record'),
                entry.position
         FROM objects AS object
         LEFT JOIN work_feed_entries AS entry
           ON entry.feed_kind = 'project'
          AND entry.feed_id = json_extract(object.canonical_json, '$.project_id')
          AND entry.object_id = object.object_id
          AND entry.object_kind = 'work_event'
          AND entry.work_id = json_extract(object.canonical_json, '$.work_id')
         WHERE object.object_kind = 'work_event'
           AND json_extract(object.canonical_json, '$.transition.kind')
               IN ('completed', 'completion_reported', 'reopened')
         ORDER BY object.object_id",
    )?;
    let mut lifecycle_rows = lifecycle_stmt.query([])?;
    while let Some(row) = lifecycle_rows.next()? {
        let raw_id: String = row.get(0)?;
        let raw_work_id: Option<String> = row.get(1)?;
        let kind: String = row.get(2)?;
        let reported_record: Option<String> = row.get(3)?;
        let position: Option<i64> = row.get(4)?;
        let id =
            ObjectId::from_stored(raw_id.clone()).ok_or(StoreError::InvalidStoredKey(raw_id))?;
        if imported_ids.contains(&id) {
            if position.is_some() {
                return Err(StoreError::InvalidWorkProjection(
                    "canonical completion lifecycle event conflicts with imported-evidence custody"
                        .into(),
                ));
            }
            continue;
        }
        let Some(position) = position else {
            return Err(StoreError::InvalidWorkProjection(
                "canonical completion lifecycle event is missing its project-feed entry".into(),
            ));
        };
        let Some(raw_work_id) = raw_work_id else {
            return Err(StoreError::InvalidWorkProjection(
                "canonical completion lifecycle event is missing its work_id".into(),
            ));
        };
        if kind == "completion_reported"
            && let Some(rec_id) = reported_record
        {
            reported_record_ids.insert(rec_id);
        }
        let work_id = super::parse_work_id(&raw_work_id)?;
        let entry = bounds.entry(work_id).or_default();
        if kind == "completed" {
            entry.native_completed += 1;
        }
        entry.native_lifecycle_count += 1;
        let is_newer = entry
            .latest_lifecycle
            .as_ref()
            .is_none_or(|(prev_pos, prev_id)| {
                position > *prev_pos || (position == *prev_pos && id > *prev_id)
            });
        if is_newer {
            entry.latest_lifecycle = Some((position, id));
        }
    }

    let local_planning_ids: std::collections::HashSet<String> = connection
        .prepare("SELECT object_id FROM objects WHERE object_kind = ?1")?
        .query_map(
            [super::super::task_sync::folder::IMPORT_PLANNING_KIND],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|raw| {
            ObjectId::from_stored(raw.clone()).is_some_and(|id| !imported_ids.contains(&id))
        })
        .collect();

    // Scan compact `(work_id, generation_index, object_id)` metadata first without
    // buffering canonical JSON bodies, sort the compact keys in `(work_id, generation_index,
    // object_id)` order, and then fetch, decode, and fold ONE `RestoredRecord` at a time.
    let mut restored_keys: Vec<(Option<String>, Option<i64>, ObjectId)> = Vec::new();
    {
        let mut meta_stmt = connection.prepare(
            "SELECT object_id,
                    CASE WHEN json_valid(canonical_json) = 1
                              AND json_type(canonical_json, '$.work_id') = 'text'
                              AND typeof(json_extract(canonical_json, '$.work_id')) = 'text'
                         THEN json_extract(canonical_json, '$.work_id')
                         ELSE NULL
                    END,
                    CASE WHEN json_valid(canonical_json) = 1
                              AND json_type(canonical_json, '$.generation_index') = 'integer'
                              AND typeof(json_extract(canonical_json, '$.generation_index')) = 'integer'
                         THEN json_extract(canonical_json, '$.generation_index')
                         ELSE NULL
                    END
             FROM objects
             WHERE object_kind = 'work_restored_record'",
        )?;
        let mut meta_rows = meta_stmt.query([])?;
        while let Some(row) = meta_rows.next()? {
            let stored_id: String = row.get(0)?;
            let id = ObjectId::from_stored(stored_id.clone())
                .ok_or(StoreError::InvalidStoredKey(stored_id))?;
            if imported_ids.contains(&id) {
                continue;
            }
            let meta_work_id: Option<String> = row.get(1)?;
            let meta_gen: Option<i64> = row.get(2)?;
            restored_keys.push((meta_work_id, meta_gen, id));
        }
    }
    restored_keys.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut active_fold: Option<WorkRestoredFold> = None;
    let flush_fold =
        |fold: Option<WorkRestoredFold>,
         bounds: &mut std::collections::BTreeMap<WorkId, BackfillBound>| {
            if let Some(fold) = fold
                && let Some((gen_i64, id)) = fold.latest_head
            {
                bounds.entry(fold.work_id).or_default().restored = Some((
                    fold.inherited_count,
                    gen_i64,
                    id,
                    fold.stats,
                    fold.note_total,
                ));
            }
        };
    let mut fetch_stmt =
        connection.prepare_cached("SELECT canonical_json FROM objects WHERE object_id = ?1")?;
    for (meta_work_id, meta_gen, id) in restored_keys {
        let bytes: Vec<u8> = fetch_stmt.query_row([id.as_str()], |row| row.get(0))?;
        let record: RestoredRecord = crate::CanonicalObject::decode_bytes(&bytes)?;
        let gen_idx = record.generation_index;
        let gen_i64 = i64::try_from(gen_idx).map_err(|_| {
            StoreError::InvalidWorkProjection("restored generation exceeds SQLite range".into())
        })?;
        if meta_work_id.as_deref() != Some(record.work_id.0.to_string().as_str())
            || meta_gen != Some(gen_i64)
        {
            return Err(StoreError::InvalidWorkProjection(
                "restored record metadata disagrees with decoded work_id or generation_index"
                    .into(),
            ));
        }
        if active_fold
            .as_ref()
            .is_some_and(|fold| fold.work_id != record.work_id)
        {
            flush_fold(active_fold.take(), &mut bounds);
        }
        let fold = active_fold.get_or_insert_with(|| WorkRestoredFold {
            work_id: record.work_id,
            expected_gen: 0,
            stats: RestoredEpisodeStats::initial(),
            note_total: 0,
            inherited_count: 0,
            saw_local: false,
            latest_head: None,
        });
        let prev = if gen_idx == fold.expected_gen {
            fold.expected_gen += 1;
            fold.stats
        } else {
            RestoredEpisodeStats::saturated()
        };
        fold.stats = next_restored_episode_stats(prev, &record);
        let is_local_proof = match record.history.events.as_slice() {
            [marker] if marker.kind == "shared_completion_proof" => marker
                .reason
                .as_deref()
                .and_then(|reason| reason.split_once(' '))
                .is_some_and(|(_, planning)| local_planning_ids.contains(planning)),
            _ => false,
        };
        let is_local_record = reported_record_ids.contains(id.as_str()) || is_local_proof;
        if is_local_record {
            fold.saw_local = true;
        } else {
            if fold.saw_local {
                return Err(StoreError::InvalidWorkProjection(
                    "inherited restored record appears after locally appended restored record"
                        .into(),
                ));
            }
            fold.inherited_count = fold.inherited_count.checked_add(1).ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "inherited restored count exceeds SQLite range".into(),
                )
            })?;
        }
        let layer_notes = i64::try_from(record.history.notes.len()).map_err(|_| {
            StoreError::InvalidWorkProjection("restored note count exceeds SQLite range".into())
        })?;
        fold.note_total = fold.note_total.checked_add(layer_notes).ok_or_else(|| {
            StoreError::InvalidWorkProjection("restored note total exceeds SQLite range".into())
        })?;
        fold.latest_head = Some((gen_i64, id));
    }
    flush_fold(active_fold.take(), &mut bounds);

    let mut inserted = 0u64;
    let mut insert = connection.prepare(
        "INSERT INTO work_completion_episode_bounds
             (work_id, has_restored, inherited_restored_count,
              latest_restored_generation, latest_restored_record_id,
              max_explicit_episode, untagged_episode_slots, restored_note_total,
              native_completed, native_lifecycle_count,
              latest_lifecycle_position, latest_lifecycle_event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    for (work_id, bound) in bounds {
        let (
            has_restored,
            inherited_count,
            latest_gen,
            latest_rec_id,
            max_explicit,
            untagged,
            note_total,
        ) = match bound.restored {
            Some((inherited_count, gen_i64, rec_id, stats, note_total)) => (
                1i64,
                inherited_count,
                Some(gen_i64),
                Some(rec_id),
                stats.max_explicit_episode,
                stats.untagged_episode_slots,
                note_total,
            ),
            None => (0i64, 0i64, None, None, None, None, 0i64),
        };
        let (latest_lc_pos, latest_lc_id) = match bound.latest_lifecycle {
            Some((pos, id)) => (Some(pos), Some(id)),
            None => (None, None),
        };
        insert.execute(params![
            work_id.0.to_string(),
            has_restored,
            inherited_count,
            latest_gen,
            latest_rec_id.as_ref().map(ObjectId::as_str),
            max_explicit,
            untagged,
            note_total,
            bound.native_completed,
            bound.native_lifecycle_count,
            latest_lc_pos,
            latest_lc_id.as_ref().map(ObjectId::as_str),
        ])?;
        inserted += 1;
    }
    Ok(inserted)
}

pub(in crate::storage::work) fn work_completed_by_restored_record_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<bool, StoreError> {
    if !item.restored || item.lifecycle != WorkLifecycle::Completed || item.active_run_id.is_some()
    {
        return Ok(false);
    }
    // Durable `work_completion_episode_bounds` records the latest local
    // completion-boundary event (`completed`, `completion_reported`, or
    // `reopened`) across subsequent `Revised` events. No local lifecycle event
    // means the restored completion record itself completed the item; otherwise
    // `completion_reported` stays seal-free while `completed` is native-sealed.
    let durable = durable_episode_bounds(connection, item.work_id)?;
    let Some((_, event_id)) = durable
        .as_ref()
        .and_then(DurableEpisodeBounds::latest_lifecycle_head)
    else {
        return Ok(true);
    };
    let transition_kind: Option<String> = connection
        .prepare_cached(
            "SELECT json_extract(canonical_json, '$.transition.kind')
             FROM objects
             WHERE object_id = ?1 AND object_kind = 'work_event'",
        )?
        .query_row([event_id.as_str()], |row| row.get(0))
        .optional()?
        .flatten();
    Ok(matches!(
        transition_kind.as_deref(),
        Some("completion_reported")
    ))
}

#[cfg(test)]
pub(in crate::storage) fn latest_restored_record_hash(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<ObjectId>, StoreError> {
    Ok(latest_restored_record(connection, work_id)?.map(|(hash, _)| hash))
}

pub(in crate::storage::work) fn latest_restored_record(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<(ObjectId, RestoredRecord)>, StoreError> {
    let row = connection
        .query_row(
            "SELECT generation_index, record_id
             FROM work_restored_records WHERE work_id = ?1
             ORDER BY generation_index DESC LIMIT 1",
            [work_id.0.to_string()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(generation, id)| read_restored_record(connection, work_id, generation, id))
        .transpose()
}

/// The newest layer installed at revision one. A graph load can install
/// several layers at once; a later local completion report adds a layer.
pub(in crate::storage::work) fn restored_record_before_report(
    connection: &Connection,
    item: &WorkItem,
    first_report: Option<&ObjectId>,
) -> Result<Option<(ObjectId, RestoredRecord)>, StoreError> {
    let work_id = item.work_id;
    let first_report = if let Some(report) = first_report {
        Some(report.as_str().to_owned())
    } else {
        let has_later_revision = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_items WHERE work_id = ?1 AND revision > ?2)",
            params![work_id.0.to_string(), item.revision],
            |row| row.get::<_, bool>(0),
        )?;
        if !has_later_revision {
            return latest_restored_record(connection, work_id);
        }
        // The historical revision walk can stop before a report that is
        // already present. Find the first local report outside that cutoff.
        connection
            .query_row(
                "SELECT json_extract(object.canonical_json, '$.transition.record')
                 FROM work_feed_entries entry INDEXED BY work_feed_entries_work_event_item
                 JOIN objects object ON object.object_id = entry.object_id
                 WHERE entry.feed_kind = 'project' AND entry.work_id = ?1
                   AND entry.work_id IS NOT NULL AND entry.object_kind = 'work_event'
                   AND object.object_kind = 'work_event'
                   AND json_extract(object.canonical_json, '$.transition.kind') = 'completion_reported'
                 ORDER BY entry.position LIMIT 1",
                [work_id.0.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
    };
    let Some(first_report) = first_report else {
        return latest_restored_record(connection, work_id);
    };
    let row = connection
        .query_row(
            "SELECT previous.generation_index, previous.record_id
             FROM work_restored_records report
             JOIN work_restored_records previous ON previous.work_id = report.work_id
               AND previous.generation_index = report.generation_index - 1
             WHERE report.work_id = ?1 AND report.record_id = ?2",
            params![work_id.0.to_string(), first_report],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(generation, id)| read_restored_record(connection, work_id, generation, id))
        .transpose()
}

fn read_restored_record(
    connection: &Connection,
    work_id: WorkId,
    generation_index: i64,
    stored_id: String,
) -> Result<(ObjectId, RestoredRecord), StoreError> {
    #[cfg(test)]
    RESTORED_RECORD_DECODES.with(|count| count.set(count.get().saturating_add(1)));
    let id =
        ObjectId::from_stored(stored_id.clone()).ok_or(StoreError::InvalidStoredKey(stored_id))?;
    let record: RestoredRecord = load_typed_work_object(connection, &id, "work_restored_record")?;
    if record.work_id != work_id
        || i64::try_from(record.generation_index).ok() != Some(generation_index)
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "restored record for {work_id:?} differs from its projection binding"
        )));
    }
    Ok((id, record))
}

pub(in crate::storage::work) fn restored_records_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<RestoredRecord>, StoreError> {
    Ok(restored_records_with_id_for_item(connection, work_id)?
        .into_iter()
        .map(|(_, record)| record)
        .collect())
}

/// View-only reader that omits unreadable restored layers and reports the first
/// error instead of aborting intact history. Strict export/audit paths continue
/// to use `restored_records_for_item`.
pub(in crate::storage::work) fn restored_records_for_view(
    connection: &Connection,
    work_id: WorkId,
) -> Result<(Vec<RestoredRecord>, Option<StoreError>), StoreError> {
    let (records, error) = restored_records_with_id_for_view(connection, work_id)?;
    Ok((
        records.into_iter().map(|(_, record)| record).collect(),
        error,
    ))
}

pub(in crate::storage::work) type AdvisoryRestoredRecordsWithId =
    (Vec<(ObjectId, RestoredRecord)>, Option<StoreError>);

pub(in crate::storage::work) fn restored_records_with_id_for_view(
    connection: &Connection,
    work_id: WorkId,
) -> Result<AdvisoryRestoredRecordsWithId, StoreError> {
    let rows = connection
        .prepare(
            "SELECT generation_index, record_id FROM work_restored_records
             WHERE work_id = ?1 ORDER BY generation_index",
        )?
        .query_map([work_id.0.to_string()], |row| {
            super::super::search_budget::record_row(connection, row)?;
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut records = Vec::with_capacity(rows.len());
    let mut first_error = None;
    for (expected, (generation, stored_record_id)) in rows.into_iter().enumerate() {
        if i64::try_from(expected).ok() != Some(generation) {
            first_error.get_or_insert_with(|| {
                StoreError::InvalidWorkProjection(format!(
                    "restored history for {work_id:?} is not dense"
                ))
            });
        }
        let Ok(actual_generation) = usize::try_from(generation) else {
            first_error.get_or_insert_with(|| {
                StoreError::InvalidWorkProjection(format!(
                    "restored history for {work_id:?} has negative generation index"
                ))
            });
            continue;
        };
        let parsed = ObjectId::from_stored(stored_record_id.clone())
            .ok_or(StoreError::InvalidStoredKey(stored_record_id))
            .and_then(|record_id| {
                let record: RestoredRecord =
                    load_typed_work_object(connection, &record_id, "work_restored_record")?;
                if record.work_id != work_id || record.generation_index != actual_generation {
                    return Err(StoreError::InvalidWorkProjection(format!(
                        "restored history for {work_id:?} differs from its projection binding"
                    )));
                }
                Ok((record_id, record))
            });
        match parsed {
            Ok(pair) => records.push(pair),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Ok((records, first_error))
}

pub(in crate::storage::work) fn restored_records_with_id_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(ObjectId, RestoredRecord)>, StoreError> {
    let rows = connection
        .prepare(
            "SELECT generation_index, record_id FROM work_restored_records
             WHERE work_id = ?1 ORDER BY generation_index",
        )?
        .query_map([work_id.0.to_string()], |row| {
            super::super::search_budget::record_row(connection, row)?;
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .enumerate()
        .map(|(expected, (generation, stored_record_id))| {
            if i64::try_from(expected).ok() != Some(generation) {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "restored history for {work_id:?} is not dense"
                )));
            }
            let record_id = ObjectId::from_stored(stored_record_id.clone())
                .ok_or(StoreError::InvalidStoredKey(stored_record_id))?;
            let record: RestoredRecord =
                load_typed_work_object(connection, &record_id, "work_restored_record")?;
            if record.work_id != work_id || record.generation_index != expected {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "restored history for {work_id:?} differs from its projection binding"
                )));
            }
            Ok((record_id, record))
        })
        .collect()
}

pub(super) fn restored_work_evidence_for_item(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Vec<(ObjectId, RestoredWorkEvidence)>, StoreError> {
    // `work_restored_evidence` and its canonical objects commit atomically in
    // one transaction. Operational reads join `objects` once in index order;
    // `doctor` checks full scalar and parent `RestoredRecord` bindings.
    let rows = connection
        .prepare(
            "SELECT e.evidence_id, o.canonical_json
             FROM work_restored_evidence e INDEXED BY work_restored_evidence_work
             LEFT JOIN objects o
               ON o.object_id = e.evidence_id
              AND o.object_kind = 'work_restored_evidence'
             WHERE e.work_id = ?1
             ORDER BY e.sequence, e.evidence_id",
        )?
        .query_map([work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(stored_hash, bytes)| {
            let hash = ObjectId::from_stored(stored_hash.clone())
                .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
            let bytes = bytes.ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!("object {hash} is missing"))
            })?;
            let evidence: RestoredWorkEvidence = serde_json::from_slice(&bytes)?;
            Ok((hash, evidence))
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::work::test_support::{actor, at, claim, root_request};
    use crate::storage::{SqliteStore, TaskSyncFolderApply};
    use crate::task_sync::progress::ExportProfile;
    use crate::{DevelopmentNoopRedactor, ProjectId};

    #[test]
    fn restored_evidence_and_completion_classification_stay_direct_while_doctor_checks_tamper() {
        use crate::storage::work::test_support::{checkpoint, complete, evidence};

        let project = ProjectId("restored-direct-reads".into());
        let mut source = SqliteStore::open_in_memory().unwrap();
        let item = source
            .create_work(
                &root_request(&project.0, "Restored direct read item", 1),
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let held = claim(&mut source, &item, "src-agent", "src-c", 2, 300);
        let proof = evidence(&mut source, &item, &held, "src-agent", "src-ev", 3);
        checkpoint(
            &mut source,
            &item,
            &held,
            "src-agent",
            "src-cp",
            4,
            std::slice::from_ref(&proof),
        );
        complete(
            &mut source,
            &item,
            &held,
            "src-agent",
            &proof,
            "src-done",
            5,
        )
        .unwrap();
        let snap = source
            .save_work_graph_snapshot(
                &project,
                &actor("saver"),
                None,
                crate::WorkGraphSnapshotDestinationKind::Stdout,
                at(6),
                &DevelopmentNoopRedactor,
            )
            .unwrap();

        let mut store = SqliteStore::open_in_memory().unwrap();
        store
            .load_work_graph_snapshot(
                &project,
                &actor("loader"),
                &serde_json::to_vec(&snap.document).unwrap(),
                false,
                at(7),
                &DevelopmentNoopRedactor,
            )
            .unwrap();

        // 1. Seal-free restored completion (no local lifecycle event) classifies as
        //    restored with 0 full lifecycle row reads and accepts late restored evidence.
        let loaded = store.get_work_item(item.work_id).unwrap();
        super::super::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
        assert!(work_completed_by_restored_record_on(&store.connection, &loaded).unwrap());
        assert_eq!(
            super::super::COMPLETION_LIFECYCLE_ROW_READS.with(std::cell::Cell::get),
            0
        );
        let mut late_actor = actor("restored-reader");
        late_actor
            .provenance_chain
            .push(crate::domain::ProvenanceLink {
                relation: crate::domain::ProvenanceRelation::DerivedFrom,
                source: crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
                reference: Some(
                    crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into(),
                ),
            });
        store
            .record_restored_work_evidence(
                &crate::domain::RecordRestoredWorkEvidenceRequest {
                    work_id: loaded.work_id,
                    expected_work_revision: loaded.revision,
                    holder: crate::SessionId("restored-reader".into()),
                    input: crate::domain::RestoredWorkEvidenceInput::Note {
                        status: false,
                        summary: "post-restore finding".into(),
                        refs: Vec::new(),
                    },
                    actor: late_actor,
                    idempotency_key: "restored-ev-1".into(),
                    recorded_at: at(8),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();

        // 2. Operational restored_work_evidence reads in 1 SQL query with 0 RestoredRecord
        //    decodes, while doctor still detects tampered sequence columns.
        RESTORED_RECORD_DECODES.with(|c| c.set(0));
        let restored_ev = store.restored_work_evidence(loaded.work_id).unwrap();
        assert_eq!(restored_ev.len(), 1);
        assert_eq!(RESTORED_RECORD_DECODES.with(std::cell::Cell::get), 0);
        store
            .connection
            .execute_batch("SAVEPOINT tamper_restored_ev")
            .unwrap();
        store
            .connection
            .execute(
                "UPDATE work_restored_evidence SET sequence = 99 WHERE work_id = ?1",
                [loaded.work_id.0.to_string()],
            )
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(
            !report.is_healthy(),
            "doctor must catch tampered work_restored_evidence sequence: {report:?}"
        );
        store
            .connection
            .execute_batch("ROLLBACK TO tamper_restored_ev; RELEASE tamper_restored_ev")
            .unwrap();
        assert!(store.verify_all().unwrap().is_healthy());

        // 3. Reopening, natively completing, and applying a scalar task-sync edit
        //    (which emits a Revised event after Completed) still classifies as native
        //    (false) with 0 full lifecycle row reads.
        store
            .reopen_work(
                &crate::domain::ReopenWorkRequest {
                    work_id: loaded.work_id,
                    expected_work_revision: store.get_work_item(loaded.work_id).unwrap().revision,
                    reason: "native follow-up".into(),
                    actor: actor("reopener"),
                    idempotency_key: "reopen-native".into(),
                    reopened_at: at(10),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let reopened = store.get_work_item(loaded.work_id).unwrap();
        let native_claim = claim(&mut store, &reopened, "native-agent", "nat-c", 11, 300);
        let native_ev = evidence(
            &mut store,
            &reopened,
            &native_claim,
            "native-agent",
            "nat-ev",
            12,
        );
        checkpoint(
            &mut store,
            &reopened,
            &native_claim,
            "native-agent",
            "nat-cp",
            13,
            std::slice::from_ref(&native_ev),
        );
        complete(
            &mut store,
            &reopened,
            &native_claim,
            "native-agent",
            &native_ev,
            "nat-done",
            14,
        )
        .unwrap();
        let before_revision = store.get_work_item(loaded.work_id).unwrap().revision;
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("host-a".into()),
        };
        let exported = store.export_task_sync_folder(&project, &profile).unwrap();
        let mut revised_tree = exported.tree.clone();
        revised_tree.tasks[0].title = "Native sealed title revised".into();
        store
            .apply_task_sync_folder(
                TaskSyncFolderApply {
                    project: &project,
                    actor: &actor("importer"),
                    tree: &revised_tree,
                    export_basis: &exported.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(15),
                },
                "rev-native-scalar",
            )
            .unwrap();
        let revised_native = store.get_work_item(loaded.work_id).unwrap();
        assert!(
            revised_native.revision > before_revision,
            "scalar edit must advance the item revision"
        );
        let latest_event_kind: String = store
            .connection
            .query_row(
                "SELECT json_extract(o.canonical_json, '$.transition.kind')
                 FROM work_feed_entries e
                 JOIN objects o ON o.object_id = e.object_id
                 WHERE e.feed_kind = 'project' AND e.work_id = ?1
                   AND e.object_kind = 'work_event'
                 ORDER BY e.position DESC LIMIT 1",
                [loaded.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(latest_event_kind, "revised");
        super::super::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
        assert!(!work_completed_by_restored_record_on(&store.connection, &revised_native).unwrap());
        assert_eq!(
            super::super::COMPLETION_LIFECYCLE_ROW_READS.with(std::cell::Cell::get),
            0
        );
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

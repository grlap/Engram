//! Shared members live in existing immutable origin/baseline documents. Reads
//! compose them with native facts; imports never create executable authority.

use super::{Connection, ObjectId, StoreError, TaskDocument, WorkItem, baseline, origin};
use crate::task_sync::{TaskSyncRefusal, activity::ActivityMap, notes::SharedNote};
use rusqlite::OptionalExtension;
use std::collections::BTreeMap;

impl super::SqliteStore {
    #[cfg(test)]
    pub(crate) fn task_sync_note_was_admitted(
        &self,
        project: &crate::ProjectId,
        work: crate::WorkId,
        note: &ObjectId,
    ) -> Result<bool, StoreError> {
        super::query::on_one_snapshot(&self.connection, |connection| {
            super::with_origin_scope(connection, || {
                note_was_admitted_on(connection, project, work, note)
            })
        })
    }

    /// Runs `action` inside one snapshot and shared planning-record cache,
    /// passing a closure that checks whether `(work, note)` was admitted in
    /// shared planning without re-decoding the same planning record per note.
    pub(crate) fn with_task_sync_note_admission_cache<T, E: From<StoreError>>(
        &self,
        project: &crate::ProjectId,
        action: impl FnOnce(
            &mut dyn FnMut(crate::WorkId, &ObjectId) -> Result<bool, StoreError>,
        ) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut outcome: Option<Result<T, E>> = None;
        super::query::on_one_snapshot(&self.connection, |connection| {
            super::with_origin_scope(connection, || {
                let mut check = |work: crate::WorkId, note: &ObjectId| {
                    note_was_admitted_on(connection, project, work, note)
                };
                outcome = Some(action(&mut check));
                Ok(())
            })
        })?;
        outcome
            .unwrap_or_else(|| Err(super::invalid("note admission cache scope did not run").into()))
    }

    /// Checks a batch of candidate note IDs for one task inside a single
    /// snapshot and shared planning-record cache, returning those that are
    /// native on this host and have not yet been admitted into shared planning.
    pub(crate) fn task_sync_unadmitted_native_notes(
        &self,
        project: &crate::ProjectId,
        work: crate::WorkId,
        candidates: &std::collections::BTreeSet<ObjectId>,
    ) -> Result<Vec<ObjectId>, StoreError> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        super::query::on_one_snapshot(&self.connection, |connection| {
            unadmitted_native_notes_on(connection, project, work, candidates)
        })
    }

    /// Returns all native notes on this host for `work` that have not yet been
    /// admitted into shared planning for `project`, bounded by the local
    /// store's own native notes for that single task.
    pub(crate) fn task_sync_local_unadmitted_native_notes(
        &self,
        project: &crate::ProjectId,
        work: crate::WorkId,
    ) -> Result<std::collections::BTreeSet<ObjectId>, StoreError> {
        #[cfg(test)]
        LOCAL_UNADMITTED_NOTE_SCANS.with(|count| count.set(count.get().saturating_add(1)));
        super::query::on_one_snapshot(&self.connection, |connection| {
            super::with_origin_scope(connection, || {
                let mut native_stmt = connection.prepare_cached(&format!(
                    "SELECT DISTINCT hash FROM ({}) notes",
                    super::super::notes::NOTE_OBJECTS
                ))?;
                let work_str = work.0.to_string();
                let native_hashes = native_stmt
                    .query_map([work_str], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut unadmitted = std::collections::BTreeSet::new();
                for hash in native_hashes {
                    let note = ObjectId::from_stored(hash)
                        .ok_or_else(|| super::invalid("native note identity is invalid"))?;
                    if !note_was_admitted_on(connection, project, work, &note)? {
                        unadmitted.insert(note);
                    }
                }
                Ok(unadmitted)
            })
        })
    }
    #[cfg(test)]
    pub(crate) fn reset_local_unadmitted_note_scans() {
        LOCAL_UNADMITTED_NOTE_SCANS.with(|count| count.set(0));
    }

    #[cfg(test)]
    pub(crate) fn local_unadmitted_note_scans() -> usize {
        LOCAL_UNADMITTED_NOTE_SCANS.with(std::cell::Cell::get)
    }
}

#[cfg(test)]
thread_local! {
    static LOCAL_UNADMITTED_NOTE_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn has_earlier_note_planning_witness(
    connection: &Connection,
    project: &crate::ProjectId,
    work_id_str: &str,
    note: &ObjectId,
    anchor_position: i64,
) -> Result<bool, StoreError> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1
                 FROM work_task_sync_shared_identity_members AS identity
                 JOIN work_feed_entries AS earlier
                   ON earlier.feed_kind = 'project'
                  AND earlier.feed_id = ?1
                  AND earlier.object_id = identity.record_id
                  AND earlier.object_kind = ?4
                 WHERE identity.family = 'note'
                   AND identity.machine = ''
                   AND identity.value = ?2
                   AND identity.work_id = ?3
                   AND earlier.position < ?5
             )",
        )?
        .query_row(
            rusqlite::params![
                project.0,
                note.as_str(),
                work_id_str,
                super::folder::IMPORT_PLANNING_KIND,
                anchor_position,
            ],
            |row| row.get(0),
        )?)
}

struct DurableAdmittedNoteRow {
    record_id: String,
    admitted_index: i64,
    admitted_json: Vec<u8>,
    entry_pos: Option<i64>,
    entry_kind: Option<String>,
    first_record: Option<String>,
    first_pos: Option<i64>,
    first_index: Option<i64>,
    first_json: Option<Vec<u8>>,
}

pub(super) fn unadmitted_native_notes_on(
    connection: &Connection,
    project: &crate::ProjectId,
    work: crate::WorkId,
    candidates: &std::collections::BTreeSet<ObjectId>,
) -> Result<Vec<ObjectId>, StoreError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    super::with_origin_scope(connection, || {
        let mut native_stmt = connection.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM ({}) notes WHERE notes.hash=?2)",
            super::super::notes::NOTE_OBJECTS
        ))?;
        let work_str = work.0.to_string();
        let mut unadmitted = Vec::new();
        for note in candidates {
            let is_native: bool = native_stmt
                .query_row(rusqlite::params![work_str, note.as_str()], |row| row.get(0))?;
            if is_native && !note_was_admitted_on(connection, project, work, note)? {
                unadmitted.push(note.clone());
            }
        }
        Ok(unadmitted)
    })
}

fn note_was_admitted_on(
    connection: &Connection,
    project: &crate::ProjectId,
    work: crate::WorkId,
    note: &ObjectId,
) -> Result<bool, StoreError> {
    let work_id_str = work.0.to_string();
    let durable: Option<DurableAdmittedNoteRow> = connection
        .prepare_cached(
            "SELECT admitted.record_id, admitted.note_index, admitted.note_json,
                    entry.position, entry.object_kind,
                    first.record_id, first.position, first.note_index, first.note_json
             FROM work_task_sync_admitted_notes AS admitted
             LEFT JOIN work_feed_entries AS entry
               ON entry.feed_kind = 'project'
              AND entry.feed_id = admitted.project_id
              AND entry.object_id = admitted.record_id
             LEFT JOIN work_task_sync_note_first_admissions AS first
               ON first.project_id = admitted.project_id
              AND first.work_id = admitted.work_id
              AND first.note_id = admitted.note_id
             WHERE admitted.project_id = ?1
               AND admitted.work_id = ?2
               AND admitted.note_id = ?3",
        )?
        .query_row(
            rusqlite::params![project.0, work_id_str, note.as_str()],
            |row| {
                Ok(DurableAdmittedNoteRow {
                    record_id: row.get(0)?,
                    admitted_index: row.get(1)?,
                    admitted_json: row.get(2)?,
                    entry_pos: row.get(3)?,
                    entry_kind: row.get(4)?,
                    first_record: row.get(5)?,
                    first_pos: row.get(6)?,
                    first_index: row.get(7)?,
                    first_json: row.get(8)?,
                })
            },
        )
        .optional()?;
    if let Some(DurableAdmittedNoteRow {
        record_id,
        admitted_index,
        admitted_json,
        entry_pos,
        entry_kind,
        first_record,
        first_pos,
        first_index,
        first_json,
    }) = durable
    {
        let (Some(entry_pos), Some(entry_kind)) = (entry_pos, entry_kind) else {
            return Err(super::invalid(
                "admitted note record disagrees with project feed",
            ));
        };
        if entry_kind != super::folder::IMPORT_PLANNING_KIND {
            return Err(super::invalid(
                "admitted note record disagrees with project feed",
            ));
        }
        if let Some(first_record) = first_record {
            if first_record != record_id || first_pos != Some(entry_pos) {
                return Err(super::invalid(
                    "admitted note anchor disagrees with first admission",
                ));
            }
            let stored: SharedNote = serde_json::from_slice(&admitted_json)?;
            let first_note = first_json
                .as_deref()
                .map(serde_json::from_slice::<SharedNote>)
                .transpose()?;
            if first_index != Some(admitted_index) || first_note.as_ref() != Some(&stored) {
                return Err(super::invalid(
                    "admitted note first-admission projection disagrees with durable admission",
                ));
            }
            if stored.id != *note {
                return Err(super::invalid(
                    "admitted note first-admission projection differs from note identity",
                ));
            }
            return Ok(true);
        }
        if has_earlier_note_planning_witness(connection, project, &work_id_str, note, entry_pos)? {
            return Err(super::invalid(
                "admitted note anchor disagrees with first admission",
            ));
        }
        let record_id = ObjectId::from_stored(record_id)
            .ok_or_else(|| super::invalid("shared note anchor identity is invalid"))?;
        let planning = origin::planning_record_cached_or_direct(connection, &record_id, project)?;
        let Some(&canonical_index) = planning.notes.get(&(work, note.clone())) else {
            return Err(super::invalid(
                "admitted note record differs from canonical planning",
            ));
        };
        let canonical_doc = planning
            .record
            .changes
            .get(&work)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                super::invalid("admitted note record differs from canonical planning")
            })?;
        let stored: SharedNote = serde_json::from_slice(&admitted_json)?;
        if i64::try_from(canonical_index).ok() != Some(admitted_index)
            || canonical_doc.notes.get(canonical_index) != Some(&stored)
        {
            return Err(super::invalid(
                "admitted note record differs from canonical planning",
            ));
        }
        return Ok(true);
    }
    let projected: Option<String> = connection
        .prepare_cached(
            "SELECT identity.record_id
             FROM work_task_sync_shared_identity_members identity
             JOIN work_feed_entries entry ON entry.object_id = identity.record_id
             WHERE identity.family = 'note' AND identity.machine = ''
               AND identity.value = ?1 AND identity.work_id = ?2
               AND entry.feed_kind = 'project' AND entry.feed_id = ?3
               AND entry.object_kind = ?4
             LIMIT 1",
        )?
        .query_row(
            rusqlite::params![
                note.as_str(),
                work_id_str,
                project.0,
                super::folder::IMPORT_PLANNING_KIND,
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(record_id) = projected {
        let record_id = ObjectId::from_stored(record_id)
            .ok_or_else(|| super::invalid("shared note anchor identity is invalid"))?;
        let planning = origin::planning_record_cached_or_direct(connection, &record_id, project)?;
        if !planning.notes.contains_key(&(work, note.clone())) {
            return Err(super::invalid(
                "shared note identity projection differs from admitted planning",
            ));
        }
        return Err(super::invalid(
            "admitted note table is missing an admitted shared note",
        ));
    }
    Ok(false)
}

/// The current shared completion text, when it corrects the same completion.
/// The completion actor identifies who completed the work; the exchanged
/// text has no independently authenticated author.
///
/// Ordinary capture compares the retained completion text first in O(1) so
/// unchanged completion text never replays completion history, and verifies a
/// live correction (tagged or untagged) by its admitted record identity in O(1)
/// instead of replaying every prior scalar edit or correction layer.
#[cfg(test)]
pub(in crate::storage) fn revised_completion_text(
    connection: &Connection,
    item: &WorkItem,
    original: &crate::WorkGraphSnapshotCompletion,
) -> Result<Option<String>, StoreError> {
    let verified_durable_bounds =
        super::super::query::verify_restored_projection_dense_coverage(connection, item.work_id)?;
    revised_completion_text_with_verified_bounds(
        connection,
        item,
        original,
        &verified_durable_bounds,
    )
}

pub(in crate::storage) fn revised_completion_text_with_verified_bounds(
    connection: &Connection,
    item: &WorkItem,
    original: &crate::WorkGraphSnapshotCompletion,
    verified_durable_bounds: &super::super::query::VerifiedDurableEpisodeBounds,
) -> Result<Option<String>, StoreError> {
    let verified_durable_bounds = verified_durable_bounds.bounds_for(item.work_id)?;
    if item.lifecycle != crate::WorkLifecycle::Completed {
        return Ok(None);
    }
    let retained = retained_with_notes_and_record(connection, item, false)?;
    let (shared, candidate_record) = match retained {
        Some((task, record)) => (task.completion, record),
        None => (None, None),
    };
    let original_actor = crate::task_sync::SharedActor::from_actor(&original.actor);
    let matching_shared = shared.as_ref().filter(|shared| {
        shared.completed_at == original.completed_at && shared.actor == original_actor
    });
    let latest_lifecycle =
        super::super::query::latest_completion_lifecycle_event_with_position_for_item(
            connection,
            &item.project_id,
            item.work_id,
        )?;
    let Some(candidate) = matching_shared.filter(|shared| shared.summary != original.summary)
    else {
        // When `original` already carries the same text as retained shared
        // state (or when retained shared state is absent), a locally linked
        // `shared_completion_proof` still originated from a local planning
        // record; verify that planning record's durable membership and
        // projection so NULL `document_json` corruption fails closed while
        // inert foreign proofs received in snapshots remain unaffected.
        let mut verified_window = None;
        let mut window_already_verified_pos: Option<i64> = None;
        if let Some((comp_pos, proof_planning)) = local_correction_proof_for_original(
            connection,
            item,
            original,
            &original_actor,
            verified_durable_bounds,
            latest_lifecycle.as_ref(),
        )? {
            if let Some(same) = matching_shared {
                verify_admitted_candidate_in_window(
                    connection,
                    item,
                    comp_pos,
                    same,
                    candidate_record.as_ref().or(Some(&proof_planning)),
                )?;
                window_already_verified_pos = Some(comp_pos);
                if candidate_record.as_ref() != Some(&proof_planning) {
                    verify_proof_planning_member_by_id(
                        connection,
                        item,
                        comp_pos,
                        &proof_planning,
                    )?;
                }
            } else {
                let work_id_str = item.work_id.0.to_string();
                let newest = verify_newest_planning_member_in_window(
                    connection,
                    item,
                    comp_pos,
                    &work_id_str,
                )?;
                verified_window = Some((comp_pos, newest));
                verify_proof_planning_member_by_id(connection, item, comp_pos, &proof_planning)?;
            }
        }
        // Always verify the newest durable planning member in the current
        // completion window before accepting a missing or unchanged rebuildable
        // baseline row, so deleting or tampering `work_task_sync_baseline`
        // never allows a superseded native or restored completion summary to be
        // published.
        let current_window_pos = match &latest_lifecycle {
            None if item.restored => Some(0),
            Some((pos, ev))
                if matches!(
                    ev.transition,
                    crate::WorkTransition::Completed { .. }
                        | crate::WorkTransition::CompletionReported { .. }
                ) =>
            {
                Some(*pos)
            }
            _ => None,
        };
        if let Some(comp_pos) = current_window_pos
            && window_already_verified_pos != Some(comp_pos)
        {
            let newest = match verified_window {
                Some((pos, newest)) if pos == comp_pos => newest,
                _ => {
                    let work_id_str = item.work_id.0.to_string();
                    verify_newest_planning_member_in_window(
                        connection,
                        item,
                        comp_pos,
                        &work_id_str,
                    )?
                }
            };
            if let Some((newest_id, newest_doc)) = newest {
                if let Some(doc) = newest_doc {
                    if candidate_record.as_ref() != Some(&newest_id)
                        || shared.as_ref() != doc.completion.as_ref()
                    {
                        return Err(super::invalid(
                            "retained shared task baseline disagrees with admitted planning completion",
                        ));
                    }
                } else {
                    let baseline_entry =
                        baseline::entries(connection, &item.project_id, [item.work_id])?
                            .remove(&item.work_id);
                    if !baseline_entry
                        .is_some_and(|entry| entry.record == newest_id && entry.document.is_none())
                    {
                        return Err(super::invalid(
                            "retained shared task baseline disagrees with admitted planning completion",
                        ));
                    }
                }
            }
        }
        return Ok(None);
    };
    let Some((comp_pos, latest_ev)) = latest_lifecycle else {
        // Pure restored completion (start_position == 0, no native lifecycle events).
        if !item.restored {
            return Ok(None);
        }
        let Some((_, record, proof_planning)) = validated_latest_restored_for_correction(
            connection,
            item.work_id,
            None,
            verified_durable_bounds,
        )?
        else {
            return Ok(None);
        };
        if let Some(comp) = &record.history.completion
            && comp.completed_at == original.completed_at
            && crate::task_sync::SharedActor::from_actor(&comp.actor) == original_actor
            && original
                .completion_episode
                .is_none_or(|tag| comp.completion_episode == Some(tag))
        {
            let result = verify_admitted_candidate_in_window(
                connection,
                item,
                0,
                candidate,
                candidate_record.as_ref(),
            )?;
            if let Some(proof_planning) = proof_planning
                && candidate_record.as_ref() != Some(&proof_planning)
            {
                verify_proof_planning_member_by_id(connection, item, 0, &proof_planning)?;
            }
            return Ok(result);
        }
        return Ok(None);
    };
    match &latest_ev.transition {
        crate::WorkTransition::CompletionReported { record: report_id } => {
            let Some((_, latest_rec, proof_planning)) = validated_latest_restored_for_correction(
                connection,
                item.work_id,
                Some(report_id),
                verified_durable_bounds,
            )?
            else {
                return Ok(None);
            };
            let Some(comp) = &latest_rec.history.completion else {
                return Err(StoreError::InvalidWorkProjection(
                    "restored completion head is missing completion data".into(),
                ));
            };
            if comp.completed_at != original.completed_at
                || crate::task_sync::SharedActor::from_actor(&comp.actor) != original_actor
                || original
                    .completion_episode
                    .is_some_and(|tag| comp.completion_episode != Some(tag))
            {
                return Ok(None);
            }
            let result = verify_admitted_candidate_in_window(
                connection,
                item,
                comp_pos,
                candidate,
                candidate_record.as_ref(),
            )?;
            if let Some(proof_planning) = proof_planning
                && candidate_record.as_ref() != Some(&proof_planning)
            {
                verify_proof_planning_member_by_id(connection, item, comp_pos, &proof_planning)?;
            }
            Ok(result)
        }
        crate::WorkTransition::Completed { .. } => {
            if original.completion_episode.is_some() {
                let episodes = completion_episodes(connection, item.work_id)?;
                return Ok(revised_completion_text_from_episodes(
                    &episodes,
                    original,
                    &original_actor,
                    candidate,
                ));
            }
            verify_admitted_candidate_in_window(
                connection,
                item,
                comp_pos,
                candidate,
                candidate_record.as_ref(),
            )
        }
        _ => Ok(None),
    }
}

/// Validates `latest_restored_record` against durable `work_completion_episode_bounds`
/// and resolves any locally linked correction proof BEFORE callers inspect
/// `history.completion`, so clearing or tampering `history.completion` on a locally
/// appended correction layer fails closed instead of falling back to an older report.
fn validated_latest_restored_for_correction(
    connection: &Connection,
    work_id: crate::WorkId,
    report_id: Option<&ObjectId>,
    durable: Option<&super::super::query::DurableEpisodeBounds>,
) -> Result<Option<(ObjectId, crate::RestoredRecord, Option<ObjectId>)>, StoreError> {
    let durable_head =
        durable.and_then(super::super::query::DurableEpisodeBounds::latest_restored_head);
    let latest = super::super::query::latest_restored_record(connection, work_id)?;
    let projected_head = latest
        .as_ref()
        .map(|(id, record)| {
            i64::try_from(record.generation_index)
                .map(|gen_idx| (gen_idx, id))
                .map_err(|_| {
                    StoreError::InvalidWorkProjection(
                        "restored generation exceeds storage bound".into(),
                    )
                })
        })
        .transpose()?;
    if durable_head != projected_head {
        return Err(StoreError::InvalidWorkProjection(
            "restored record projection disagrees with durable restored head".into(),
        ));
    }
    let Some((latest_rec_id, latest_rec)) = latest else {
        if report_id.is_some() {
            return Err(StoreError::InvalidWorkProjection(
                "completion_reported lifecycle boundary references an unknown restored record"
                    .into(),
            ));
        }
        return Ok(None);
    };
    if report_id == Some(&latest_rec_id) {
        return Ok(Some((latest_rec_id, latest_rec, None)));
    }
    let proof_planning =
        super::reported::linked_correction_proof_planning_id(connection, &latest_rec)?;
    let is_locally_appended = durable.is_some_and(|bounds| {
        bounds.has_restored
            && i64::try_from(latest_rec.generation_index)
                .is_ok_and(|gen_idx| gen_idx >= bounds.inherited_restored_count)
    });
    if proof_planning.is_none() && (report_id.is_some() || is_locally_appended) {
        return Err(StoreError::InvalidWorkProjection(
            "locally appended restored record is not a linked shared completion proof".into(),
        ));
    }
    Ok(Some((latest_rec_id, latest_rec, proof_planning)))
}

fn local_correction_proof_for_original(
    connection: &Connection,
    item: &WorkItem,
    original: &crate::WorkGraphSnapshotCompletion,
    original_actor: &crate::task_sync::SharedActor,
    verified_durable_bounds: Option<&super::super::query::DurableEpisodeBounds>,
    latest_lifecycle: Option<&(i64, crate::WorkEvent)>,
) -> Result<Option<(i64, ObjectId)>, StoreError> {
    let (comp_pos, report_id) = match latest_lifecycle {
        None if item.restored => (0, None),
        Some((pos, ev)) => match &ev.transition {
            crate::WorkTransition::CompletionReported { record } => (*pos, Some(record)),
            _ => return Ok(None),
        },
        None => return Ok(None),
    };
    let Some((_, latest_rec, Some(proof_planning))) = validated_latest_restored_for_correction(
        connection,
        item.work_id,
        report_id,
        verified_durable_bounds,
    )?
    else {
        return Ok(None);
    };
    let Some(comp) = &latest_rec.history.completion else {
        return Err(StoreError::InvalidWorkProjection(
            "linked shared completion proof is missing completion data".into(),
        ));
    };
    if comp.completed_at != original.completed_at
        || crate::task_sync::SharedActor::from_actor(&comp.actor) != *original_actor
        || original
            .completion_episode
            .is_some_and(|tag| comp.completion_episode != Some(tag))
    {
        return Ok(None);
    }
    Ok(Some((comp_pos, proof_planning)))
}

fn verify_newest_planning_member_in_window(
    connection: &Connection,
    item: &WorkItem,
    comp_pos: i64,
    work_id_str: &str,
) -> Result<Option<(ObjectId, Option<TaskDocument>)>, StoreError> {
    let newest_affected: Option<(i64, Option<String>)> = connection
        .prepare_cached(
            "SELECT task.position, member.record_id
             FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
             JOIN work_feed_entries AS entry
               ON entry.feed_kind = 'project'
              AND entry.feed_id = task.project_id
              AND entry.position = task.position
             LEFT JOIN work_task_sync_planning_members AS member
               ON member.project_id = task.project_id
              AND member.work_id = task.work_id
              AND member.position = task.position
             WHERE task.project_id = ?1
               AND task.work_id = ?2
               AND task.position >= ?3
               AND task.is_planning = 1
               AND entry.object_kind = 'task_sync_import_planning'
             ORDER BY task.position DESC
             LIMIT 1",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, work_id_str, comp_pos],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    if matches!(newest_affected, Some((_, None))) {
        return Err(super::invalid(
            "durable planning membership table is missing an affected task position",
        ));
    }
    // Always verify the single newest durable planning member in [comp_pos, ∞)
    // WITHOUT filtering on nullable derived `document_json`, so a corrupted NULL
    // projection on a live correction fails closed instead of being skipped.
    let newest_durable: Option<(i64, String)> = connection
        .prepare_cached(
            "SELECT position, record_id
             FROM work_task_sync_planning_members
             WHERE project_id = ?1
               AND work_id = ?2
               AND position >= ?3
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, work_id_str, comp_pos],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((newest_pos, newest_raw)) = newest_durable {
        if newest_affected.as_ref().is_none_or(|(aff_pos, aff_rec)| {
            *aff_pos != newest_pos || aff_rec.as_deref() != Some(newest_raw.as_str())
        }) {
            return Err(super::invalid(
                "shared planning affected-task projection disagrees with durable planning membership",
            ));
        }
        let newest_id = ObjectId::from_stored(newest_raw)
            .ok_or_else(|| super::invalid("shared planning record identity is invalid"))?;
        let doc = verify_planning_member_on(connection, item, newest_pos, &newest_id, work_id_str)?;
        Ok(Some((newest_id, doc)))
    } else {
        Ok(None)
    }
}

fn verify_proof_planning_member_by_id(
    connection: &Connection,
    item: &WorkItem,
    comp_pos: i64,
    record_id: &ObjectId,
) -> Result<(), StoreError> {
    let work_id_str = item.work_id.0.to_string();
    let candidate_feed: Option<(i64, String)> = connection
        .prepare_cached(
            "SELECT position, object_kind
             FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_id = ?2",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, record_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((candidate_pos, candidate_kind)) = candidate_feed else {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    };
    if candidate_kind != super::folder::IMPORT_PLANNING_KIND || candidate_pos < comp_pos {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    }
    let durable_present: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_planning_members
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND position = ?3
                   AND record_id = ?4
             )",
        )?
        .query_row(
            rusqlite::params![
                item.project_id.0,
                &work_id_str,
                candidate_pos,
                record_id.as_str()
            ],
            |row| row.get(0),
        )?;
    if !durable_present {
        return Err(super::invalid(
            "durable planning membership table is missing an affected task position",
        ));
    }
    let _ = verify_planning_member_on(connection, item, candidate_pos, record_id, &work_id_str)?;
    Ok(())
}

fn verify_planning_member_on(
    connection: &Connection,
    item: &WorkItem,
    position: i64,
    record: &ObjectId,
    work_id_str: &str,
) -> Result<Option<TaskDocument>, StoreError> {
    let feed_entry: Option<(String, String)> = connection
        .prepare_cached(
            "SELECT object_id, object_kind
             FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND position = ?2",
        )?
        .query_row(rusqlite::params![item.project_id.0, position], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let Some((feed_object_id, feed_object_kind)) = feed_entry else {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    };
    if feed_object_id != record.as_str() || feed_object_kind != super::folder::IMPORT_PLANNING_KIND
    {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    }
    let durable_row: Option<Option<Vec<u8>>> = connection
        .prepare_cached(
            "SELECT document_json FROM work_task_sync_planning_members
             WHERE project_id = ?1 AND work_id = ?2 AND position = ?3 AND record_id = ?4",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, work_id_str, position, record.as_str()],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?;
    let Some(durable_bytes) = durable_row else {
        return Err(super::invalid(
            "durable planning membership table is missing an affected task position",
        ));
    };
    let change = durable_bytes
        .as_deref()
        .map(serde_json::from_slice::<TaskDocument>)
        .transpose()?;
    let coverage_present: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_project_feed_coverage
                 WHERE project_id = ?1 AND position = ?2
             )",
        )?
        .query_row(rusqlite::params![item.project_id.0, position], |row| {
            row.get(0)
        })?;
    if !coverage_present {
        return Err(super::invalid(
            "shared planning feed coverage projection is missing",
        ));
    }
    let affected_present: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_project_feed_tasks
                 WHERE project_id = ?1 AND work_id = ?2 AND position = ?3 AND is_planning = 1
             )",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, work_id_str, position],
            |row| row.get(0),
        )?;
    if !affected_present {
        return Err(super::invalid(
            "shared planning affected-task projection is missing",
        ));
    }
    let member: Option<Option<Vec<u8>>> = connection
        .prepare_cached(
            "SELECT document_json FROM work_task_sync_document_members
             WHERE record_id = ?1 AND work_id = ?2",
        )?
        .query_row(rusqlite::params![record.as_str(), work_id_str], |row| {
            row.get::<_, Option<Vec<u8>>>(0)
        })
        .optional()?;
    let Some(bytes) = member else {
        return Err(super::invalid(
            "shared planning member projection is missing",
        ));
    };
    match (change, bytes) {
        (Some(document), Some(bytes)) => {
            if serde_json::from_slice::<TaskDocument>(&bytes)? != document {
                return Err(super::invalid(
                    "shared planning projection differs from canonical document",
                ));
            }
            Ok(Some(document))
        }
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(super::invalid(
            "shared planning projection differs from canonical document",
        )),
    }
}

fn verify_admitted_candidate_in_window(
    connection: &Connection,
    item: &WorkItem,
    comp_pos: i64,
    candidate: &crate::task_sync::SharedCompletion,
    candidate_record: Option<&ObjectId>,
) -> Result<Option<String>, StoreError> {
    let work_id_str = item.work_id.0.to_string();
    let newest_verified_doc =
        verify_newest_planning_member_in_window(connection, item, comp_pos, &work_id_str)?;

    let Some(record_id) = candidate_record else {
        return Ok(newest_verified_doc
            .and_then(|(_, doc)| doc)
            .filter(|doc| doc.completion.as_ref() == Some(candidate))
            .map(|_| candidate.summary.clone()));
    };
    // Verify the exact admitted candidate record by identity, never by derived
    // `document_json IS NOT NULL`.
    let candidate_feed: Option<(i64, String)> = connection
        .prepare_cached(
            "SELECT position, object_kind
             FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_id = ?2",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, record_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((candidate_pos, candidate_kind)) = candidate_feed else {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    };
    if candidate_kind != super::folder::IMPORT_PLANNING_KIND {
        return Err(super::invalid(
            "shared planning membership disagrees with project feed",
        ));
    }
    if candidate_pos < comp_pos {
        return Ok(None);
    }
    let durable_present: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_planning_members
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND position = ?3
                   AND record_id = ?4
             )",
        )?
        .query_row(
            rusqlite::params![
                item.project_id.0,
                work_id_str,
                candidate_pos,
                record_id.as_str()
            ],
            |row| row.get(0),
        )?;
    if !durable_present {
        return Err(super::invalid(
            "durable planning membership table is missing an affected task position",
        ));
    }
    let verified_doc = match newest_verified_doc {
        Some((newest_id, doc)) if newest_id == *record_id => doc,
        Some((_, Some(_))) => {
            return Err(super::invalid(
                "shared planning membership disagrees with baseline",
            ));
        }
        Some((_, None)) | None => {
            verify_planning_member_on(connection, item, candidate_pos, record_id, &work_id_str)?
        }
    };
    if verified_doc
        .as_ref()
        .and_then(|doc| doc.completion.as_ref())
        == Some(candidate)
    {
        Ok(Some(candidate.summary.clone()))
    } else {
        Err(super::invalid(
            "retained shared task baseline disagrees with admitted planning completion",
        ))
    }
}

pub(in crate::storage) fn revised_completion_text_with_episodes(
    connection: &Connection,
    item: &WorkItem,
    original: &crate::WorkGraphSnapshotCompletion,
    episodes: &[CompletionEpisode],
) -> Result<Option<String>, StoreError> {
    let shared = retained_with_notes(connection, item, false)?.and_then(|task| task.completion);
    let original_actor = crate::task_sync::SharedActor::from_actor(&original.actor);
    let current_episode_last = episodes
        .iter()
        .enumerate()
        .rev()
        .find(|(idx, ep)| {
            ep.end_position.is_none()
                && ep.revisions[0].completed_at == original.completed_at
                && ep.revisions[0].actor == original_actor
                && original
                    .completion_episode
                    .is_none_or(|tag| ep.episode_id(*idx) == tag)
        })
        .and_then(|(_, ep)| ep.revisions.last());
    if let Some(last) = current_episode_last
        && last.summary != original.summary
    {
        let Some(shared_comp) = shared.as_ref() else {
            return Err(super::invalid(
                "retained shared task baseline disagrees with admitted planning completion",
            ));
        };
        if shared_comp.completed_at != original.completed_at
            || shared_comp.actor != original_actor
            || shared_comp.summary != last.summary
        {
            return Err(super::invalid(
                "retained shared task baseline disagrees with admitted planning completion",
            ));
        }
        return Ok(Some(last.summary.clone()));
    }
    let Some(candidate) = shared.filter(|shared| {
        shared.completed_at == original.completed_at
            && shared.actor == original_actor
            && shared.summary != original.summary
    }) else {
        return Ok(None);
    };
    Ok(revised_completion_text_from_episodes(
        episodes,
        original,
        &original_actor,
        &candidate,
    ))
}

fn revised_completion_text_from_episodes(
    episodes: &[CompletionEpisode],
    original: &crate::WorkGraphSnapshotCompletion,
    original_actor: &crate::task_sync::SharedActor,
    candidate: &crate::task_sync::SharedCompletion,
) -> Option<String> {
    let current = episodes.iter().enumerate().rev().find(|(idx, ep)| {
        ep.end_position.is_none()
            && ep.revisions[0].completed_at == original.completed_at
            && ep.revisions[0].actor == *original_actor
            && original
                .completion_episode
                .is_none_or(|tag| ep.episode_id(*idx) == tag)
    });
    current.and_then(|(_, ep)| {
        ep.revisions
            .last()
            .filter(|last| last.summary != original.summary && last.summary == candidate.summary)
            .map(|last| last.summary.clone())
    })
}

/// The old and current text when shared planning corrected a completion.
#[cfg(test)]
pub(in crate::storage) fn completion_text_correction(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Option<(String, String)>, StoreError> {
    super::super::query::on_one_snapshot(connection, |connection| {
        completion_text_correction_on(connection, id)
    })
}

/// Whether text belongs to a completion that a later shared document corrected.
/// This also examines earlier generations after a task has been reopened.
#[cfg(test)]
pub(in crate::storage) fn superseded_completion_text(
    connection: &Connection,
    id: crate::WorkId,
    text: &str,
) -> Result<bool, StoreError> {
    Ok(superseded_completion_texts(connection, id)?.contains(text))
}

#[cfg(test)]
pub(in crate::storage) fn superseded_completion_texts(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<std::collections::BTreeSet<String>, StoreError> {
    let groups = completion_revision_groups(connection, id)?;
    if groups.is_empty() {
        return Ok(std::collections::BTreeSet::default());
    }
    let mut result = std::collections::BTreeSet::new();
    let mut final_texts = std::collections::BTreeSet::new();
    for group in groups {
        if let Some(last) = group.last() {
            final_texts.insert(last.summary.clone());
            for old in &group {
                if old.summary != last.summary {
                    result.insert(old.summary.clone());
                }
            }
        }
    }
    for text in final_texts {
        result.remove(&text);
    }
    if let Some(current) = current_completion(connection, id)? {
        result.remove(&current.summary);
    }
    Ok(result)
}

fn superseded_restored_record_ids_from_episodes(
    episodes: &[CompletionEpisode],
) -> std::collections::BTreeSet<ObjectId> {
    let mut superseded = std::collections::BTreeSet::new();
    for episode in episodes {
        let Some(last) = episode.revisions.last() else {
            continue;
        };
        for (record_id, _, summary) in &episode.restored_layers {
            if summary != &last.summary {
                superseded.insert(record_id.clone());
            }
        }
    }
    superseded
}

/// Restored record object ids whose completion prose was superseded by a later
/// shared text correction of the same completion episode.
#[cfg(test)]
pub(in crate::storage) fn superseded_restored_record_ids(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<std::collections::BTreeSet<ObjectId>, StoreError> {
    super::super::query::on_one_snapshot(connection, |connection| {
        Ok(superseded_restored_record_ids_from_episodes(
            &completion_episodes(connection, id)?,
        ))
    })
}

/// Generation indices of restored records whose completion prose was superseded
/// by a later shared text correction of that exact completion episode.
#[cfg(test)]
pub(in crate::storage) fn superseded_completion_generations(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<std::collections::BTreeSet<usize>, StoreError> {
    Ok(superseded_completion_sets(connection, id)?.generations)
}

/// Episode-scoped classification of a restored `shared_completion_text` marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoredMarkerClassification {
    /// Superseded original completion text (author is the original completer).
    SupersededOriginal,
    /// Superseded intermediate shared edit (editor not recorded).
    SupersededEdit,
    /// Unsuperseded original completion text (author is the original completer).
    Original,
    /// Active shared completion text edit (editor not recorded).
    SharedEdit,
}

#[cfg(test)]
thread_local! {
    pub(in crate::storage) static CHECKPOINT_LOOKUP_STEPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static SUPERSEDED_INDEX_BUILD_STEPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static BLOCK_INTERN_PEAK_KEY_UNITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

const MULTI_EPOCH_PAIR_CACHE_THRESHOLD: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompactGroupMatch {
    Empty,
    One(usize),
    Few([usize; 4], u8),
    AllOwners,
    /// Dense proper intersection (`len * 2 > owners.len()`, `< owners.len()`):
    /// resolved per epoch by scanning `epoch_owners_by_first_gen` in ascending
    /// `first_gen` order and stopping at the first matching owner (`<= owners - len + 1` steps).
    Dense,
    AllSummary,
    /// Sparse exact intersection (`5 <= len <= owners.len() / 2`, `< summary_group.len()`):
    /// retained under `multi_epoch_memo_cap` / `multi_epoch_retained_indexed_cap` so
    /// shared owner epochs scan only the `len` matching episodes.
    Subset(Vec<usize>),
}

impl CompactGroupMatch {
    fn weight(&self) -> usize {
        match self {
            Self::Empty | Self::One(_) | Self::AllOwners | Self::Dense | Self::AllSummary => 1,
            Self::Few(_, len) => usize::from(*len),
            Self::Subset(eps) => eps.len().max(1),
        }
    }
}

struct MatchAccumulator {
    count: usize,
    first_four: [usize; 4],
    overflow: Vec<usize>,
}

impl MatchAccumulator {
    const fn new() -> Self {
        Self {
            count: 0,
            first_four: [0; 4],
            overflow: Vec::new(),
        }
    }

    fn push(&mut self, ep_id: usize) {
        if self.count < 4 {
            self.first_four[self.count] = ep_id;
        } else {
            self.overflow.push(ep_id);
        }
        self.count = self.count.saturating_add(1);
    }

    fn finish(self, owners_len: usize, summary_group_len: usize) -> CompactGroupMatch {
        match self.count {
            0 => CompactGroupMatch::Empty,
            1 => CompactGroupMatch::One(self.first_four[0]),
            n if n == owners_len => CompactGroupMatch::AllOwners,
            n if n <= 4 => CompactGroupMatch::Few(self.first_four, u8::try_from(n).unwrap_or(4)),
            n if n.saturating_mul(2) > owners_len => CompactGroupMatch::Dense,
            n if n == summary_group_len => CompactGroupMatch::AllSummary,
            _ => {
                let mut eps = Vec::with_capacity(self.count);
                eps.extend_from_slice(&self.first_four);
                eps.extend(self.overflow);
                CompactGroupMatch::Subset(eps)
            }
        }
    }
}

#[derive(Debug, Default)]
struct MultiEpochCacheState {
    /// Bounded FIFO memo of learned `(owner_group_id, summary_group_id) -> CompactGroupMatch`
    /// outcomes, preserved across `indexed_groups` FIFO evictions and capped to
    /// `multi_epoch_memo_cap` weighted units (`1` for scalar outcomes, `len` for `Few`/`Subset`).
    og_sg_cache: BTreeMap<(usize, usize), CompactGroupMatch>,
    og_sg_order: std::collections::VecDeque<(usize, usize)>,
    retained_memo_units: usize,
    #[cfg(test)]
    memo_evictions: usize,
    /// Cumulative fresh high-fanout probe work per owner group since its last promotion.
    group_probe_work: BTreeMap<usize, usize>,
    /// Active promoted owner-group indexes (`group_id -> (summary_group_id -> CompactGroupMatch)`),
    /// globally capped to `multi_epoch_retained_indexed_cap` weighted entries via FIFO eviction.
    indexed_groups: BTreeMap<usize, BTreeMap<usize, CompactGroupMatch>>,
    indexed_order: std::collections::VecDeque<usize>,
    retained_indexed_entries: usize,
    #[cfg(test)]
    index_promotions: usize,
    /// Bounded FIFO per-`(owner_order_id, summary_group_id)` earliest matching owner episode cache
    /// for `Dense`, `AllSummary`, and `Subset` hits, capped to `multi_epoch_memo_cap`.
    /// Every epoch sharing `owner_order_id` shares the exact same first matching owner episode and
    /// resolves its epoch-local `first_gen` in O(1) via `multi_epoch_owner_first_gen`.
    order_sg_first_owner: BTreeMap<(usize, usize), usize>,
    order_sg_order: std::collections::VecDeque<(usize, usize)>,
    #[cfg(test)]
    order_first_owner_evictions: usize,
    /// Bounded FIFO set of proven all-excluded `(block_id, sg_id)` pairs for pre-interned
    /// aligned power-of-2 owner-order prefix blocks (`owner_order_blocks`), capped to
    /// `multi_epoch_memo_cap` entries. Lookups index `owner_order_blocks` in O(1) with zero
    /// copying, sorting, or interning.
    block_sg_excluded: std::collections::BTreeSet<(usize, usize)>,
    block_sg_excluded_order: std::collections::VecDeque<(usize, usize)>,
    max_excluded_block_len: usize,
    #[cfg(test)]
    block_skip_hits: usize,
    #[cfg(test)]
    block_excluded_evictions: usize,
    /// Cumulative unpromoted owner-order scan work per `order_id` since its last promotion.
    order_probe_work: BTreeMap<usize, usize>,
    /// Active promoted per-order earliest-owner indexes (`order_id -> (sg_id -> first_ep)`),
    /// globally capped to `multi_epoch_memo_cap` entries via FIFO eviction so hot distinct
    /// owner orders with unshared excluded prefixes batch-resolve all summary groups in one
    /// deduplicated forward pass.
    indexed_orders: BTreeMap<usize, BTreeMap<usize, usize>>,
    indexed_orders_order: std::collections::VecDeque<usize>,
    retained_indexed_order_entries: usize,
    #[cfg(test)]
    order_index_promotions: usize,
    #[cfg(test)]
    order_index_evictions: usize,
    /// Per-owner-group index for multi-owner `(generation_index, lifecycle_segment)`
    /// and `summary_id` overlap checks when both candidate sets exceed 2 episodes.
    /// Keyed by interned `seg_owner_group_id` so identical co-owner sets across
    /// generations share cached `(summary_sig_id -> bool)` results and promoted
    /// co-owner multi-episode summary-signature unions, bounded globally to
    /// `seg_index_retained_cap` entries via FIFO eviction.
    seg_group_indexes: std::collections::HashMap<usize, ActiveSegmentSummaryIndex>,
    seg_group_order: std::collections::VecDeque<usize>,
    retained_seg_index_entries: usize,
    #[cfg(test)]
    seg_memo_hits: usize,
    #[cfg(test)]
    seg_index_promotions: usize,
    #[cfg(test)]
    seg_index_evictions: usize,
}

/// Per-owner-group index for multi-owner `(generation_index, lifecycle_segment)`
/// checkpoint lookups. Starts as a `summary_sig_id`-keyed memo shared across all
/// generations with the same co-owner set and promotes to the exact union of
/// co-owner multi-episode (`len > 2`) `summary_sig_id`s once cumulative probe
/// work reaches the owner group's multi-episode signature budget.
#[derive(Debug)]
enum ActiveSegmentSummaryIndex {
    Memo {
        results: std::collections::HashMap<usize, bool>,
        probe_work: usize,
        owner_summary_budget: usize,
    },
    Materialized(std::collections::HashSet<usize>),
}

impl ActiveSegmentSummaryIndex {
    fn weight(&self) -> usize {
        match self {
            Self::Memo { results, .. } => results.len().max(1),
            Self::Materialized(union) => union.len().max(1),
        }
    }
}

impl MultiEpochCacheState {
    fn insert_memo(&mut self, key: (usize, usize), val: CompactGroupMatch, cap: usize) {
        if cap == 0 || self.og_sg_cache.contains_key(&key) {
            return;
        }
        let units = val.weight();
        // Subset weight n <= owners.len() / 2 <= |multi-epoch episodes| <=
        // multi_epoch_retained_indexed_cap <= multi_epoch_memo_cap.
        debug_assert!(
            units <= cap,
            "CompactGroupMatch weight {units} must fit within multi_epoch_memo_cap {cap}"
        );
        if units > cap {
            return;
        }
        while self.retained_memo_units.saturating_add(units) > cap {
            let Some(evict_key) = self.og_sg_order.pop_front() else {
                break;
            };
            if let Some(old_val) = self.og_sg_cache.remove(&evict_key) {
                self.retained_memo_units =
                    self.retained_memo_units.saturating_sub(old_val.weight());
                #[cfg(test)]
                {
                    self.memo_evictions = self.memo_evictions.saturating_add(1);
                }
            }
        }
        self.og_sg_cache.insert(key, val);
        self.og_sg_order.push_back(key);
        self.retained_memo_units = self.retained_memo_units.saturating_add(units);
    }

    fn insert_order_first_owner(&mut self, key: (usize, usize), first_ep: usize, cap: usize) {
        if cap == 0 || self.order_sg_first_owner.contains_key(&key) {
            return;
        }
        while self.order_sg_first_owner.len() >= cap {
            let Some(evict_key) = self.order_sg_order.pop_front() else {
                break;
            };
            if self.order_sg_first_owner.remove(&evict_key).is_some() {
                #[cfg(test)]
                {
                    self.order_first_owner_evictions =
                        self.order_first_owner_evictions.saturating_add(1);
                }
            }
        }
        self.order_sg_first_owner.insert(key, first_ep);
        self.order_sg_order.push_back(key);
    }

    fn insert_block_excluded(&mut self, key: (usize, usize), block_len: usize, cap: usize) {
        if cap == 0 || self.block_sg_excluded.contains(&key) {
            return;
        }
        while self.block_sg_excluded.len() >= cap {
            let Some(evict_key) = self.block_sg_excluded_order.pop_front() else {
                break;
            };
            if self.block_sg_excluded.remove(&evict_key) {
                #[cfg(test)]
                {
                    self.block_excluded_evictions = self.block_excluded_evictions.saturating_add(1);
                }
            }
        }
        self.block_sg_excluded.insert(key);
        self.block_sg_excluded_order.push_back(key);
        if block_len > self.max_excluded_block_len {
            self.max_excluded_block_len = block_len;
        }
    }

    fn insert_indexed_order(
        &mut self,
        order_id: usize,
        order_first: BTreeMap<usize, usize>,
        cap: usize,
    ) {
        if cap == 0 || self.indexed_orders.contains_key(&order_id) {
            return;
        }
        let new_entries = order_first.len();
        if new_entries > cap {
            return;
        }
        while self
            .retained_indexed_order_entries
            .saturating_add(new_entries)
            > cap
        {
            let Some(evict_order) = self.indexed_orders_order.pop_front() else {
                break;
            };
            if let Some(old_map) = self.indexed_orders.remove(&evict_order) {
                self.retained_indexed_order_entries = self
                    .retained_indexed_order_entries
                    .saturating_sub(old_map.len());
                #[cfg(test)]
                {
                    self.order_index_evictions = self.order_index_evictions.saturating_add(1);
                }
            }
        }
        self.indexed_orders.insert(order_id, order_first);
        self.indexed_orders_order.push_back(order_id);
        self.retained_indexed_order_entries = self
            .retained_indexed_order_entries
            .saturating_add(new_entries);
        #[cfg(test)]
        {
            self.order_index_promotions = self.order_index_promotions.saturating_add(1);
        }
    }

    fn evict_seg_groups_to_fit(&mut self, extra_weight: usize, keep_group: usize, cap: usize) {
        // Evict oldest eligible groups in strict FIFO insertion-age order without
        // moving `keep_group` to the back when it grows.
        let mut idx = 0usize;
        while self.retained_seg_index_entries.saturating_add(extra_weight) > cap
            && idx < self.seg_group_order.len()
        {
            if self.seg_group_order[idx] == keep_group {
                idx = idx.saturating_add(1);
                continue;
            }
            let Some(candidate) = self.seg_group_order.remove(idx) else {
                break;
            };
            if let Some(removed) = self.seg_group_indexes.remove(&candidate) {
                self.retained_seg_index_entries = self
                    .retained_seg_index_entries
                    .saturating_sub(removed.weight());
                #[cfg(test)]
                {
                    self.seg_index_evictions = self.seg_index_evictions.saturating_add(1);
                }
            }
        }
    }
}

/// Snapshot-scoped superseded completion generations, per-episode and
/// per-global-lifecycle-epoch superseded summaries (recording the earliest
/// owning generation within each epoch so ownership applies forward only),
/// and per-marker `(generation_index, event_idx)` classifications.
///
/// Logically immutable after construction; each unique superseded summary string
/// is cloned once into `summary_intern` so every internal map and cache holds
/// `usize` identifiers only, all cache structures are bounded by input-proportional
/// FIFO caps, and all backing maps read by memoized lookups are kept private.
#[derive(Debug, Default)]
pub(crate) struct SupersededCompletionSets {
    pub generations: std::collections::BTreeSet<usize>,
    summary_intern: BTreeMap<String, usize>,
    /// All episodes (sorted, deduplicated) that superseded each interned `summary_id`.
    summary_all_eps: Vec<Vec<usize>>,
    /// Interned signature id of `summary_all_eps[summary_id]` so summaries
    /// superseded by the exact same episode set share multi-owner overlap memos.
    summary_all_eps_sig: Vec<usize>,
    /// Per-episode deduplicated `summary_sig_id`s for summaries superseded by
    /// more than 2 episodes (the only summaries that reach multi-owner indexing).
    episode_multi_ep_sigs: std::collections::HashMap<usize, Vec<usize>>,
    /// Global FIFO cap on retained entries across `seg_group_indexes`.
    seg_index_retained_cap: usize,
    layer_segment_owners: std::collections::HashMap<(usize, usize), Vec<usize>>,
    /// Interned owner-set group id for each multi-owner `(generation_index, lifecycle_segment)`
    /// so identical co-owner sets across generations share overlap memos and promotions.
    layer_segment_owner_group: std::collections::HashMap<(usize, usize), usize>,
    /// Precomputed multi-episode (`len > 2`) signature budget per interned owner group.
    layer_owner_group_budget: Vec<usize>,
    layer_segment_owner_set: std::collections::HashSet<(usize, usize, usize)>,
    episode_owned_epoch_first_gen: std::collections::HashMap<(usize, usize), usize>,
    epoch_earliest_owner_gen: std::collections::HashMap<usize, usize>,
    epoch_owner_first_gens: std::collections::HashMap<usize, Vec<(usize, usize)>>,
    #[cfg(test)]
    episode_summaries: BTreeMap<usize, std::collections::BTreeSet<String>>,
    episode_summary_ids: BTreeMap<usize, std::collections::BTreeSet<usize>>,
    episode_sg_ids: BTreeMap<usize, std::collections::BTreeSet<usize>>,
    sg_signatures: Vec<Vec<usize>>,
    episode_sg_sig: BTreeMap<usize, usize>,
    generation_epoch_base: BTreeMap<usize, usize>,
    epoch_summary_min_gen: BTreeMap<usize, BTreeMap<usize, usize>>,
    epoch_owner_group: BTreeMap<usize, usize>,
    epoch_owner_order: BTreeMap<usize, usize>,
    owner_order_groups: Vec<Vec<usize>>,
    /// Pre-interned aligned power-of-2 block IDs for Dense-eligible `owner_order_groups` entries
    /// (populated only when at least two orders satisfy `n > 8 && max_sg_len * 2 > n`; empty for
    /// all other orders). When populated, `owner_order_blocks[order_id][level][chunk]` is the
    /// canonical sorted-set ID for
    /// `owner_order_groups[order_id][(chunk << (level + 2)) .. ((chunk + 1) << (level + 2))]`
    /// across all levels where `(4 << level) * 2 < order.len()`. Total stored IDs `< 0.5 * sum(|order|)`.
    owner_order_blocks: Vec<Vec<Vec<usize>>>,
    epoch_min_first_gen: BTreeMap<usize, usize>,
    owner_groups: Vec<Vec<usize>>,
    owner_group_sg_total: Vec<usize>,
    owner_group_unique_sig_sg_total: Vec<usize>,
    multi_epoch_retained_indexed_cap: usize,
    multi_epoch_memo_cap: usize,
    summary_groups: Vec<Vec<usize>>,
    summary_to_sg: Vec<Option<usize>>,
    multi_epoch_owner_first_gen: BTreeMap<(usize, usize), usize>,
    multi_epoch_cache: std::cell::RefCell<MultiEpochCacheState>,
    pub marker_classifications: BTreeMap<(usize, usize), RestoredMarkerClassification>,
}

#[cfg(test)]
impl SupersededCompletionSets {
    pub(in crate::storage) fn episode_summaries(
        &self,
    ) -> &BTreeMap<usize, std::collections::BTreeSet<String>> {
        &self.episode_summaries
    }

    pub(in crate::storage) fn interned_summary_count(&self) -> usize {
        self.summary_intern.len()
    }

    pub(in crate::storage) fn multi_epoch_owner_count(&self, epoch: usize) -> usize {
        self.epoch_owner_group
            .get(&epoch)
            .map_or(0, |&group_id| self.owner_groups[group_id].len())
    }

    pub(in crate::storage) fn multi_epoch_cached_pair_count(&self) -> usize {
        self.multi_epoch_cache.borrow().og_sg_cache.len()
    }

    pub(in crate::storage) fn multi_epoch_retained_memo_units(&self) -> usize {
        self.multi_epoch_cache.borrow().retained_memo_units
    }

    pub(in crate::storage) fn multi_epoch_memo_cap(&self) -> usize {
        self.multi_epoch_memo_cap
    }

    pub(in crate::storage) fn multi_epoch_memo_evictions(&self) -> usize {
        self.multi_epoch_cache.borrow().memo_evictions
    }

    pub(in crate::storage) fn multi_epoch_indexed_group_count(&self) -> usize {
        self.multi_epoch_cache.borrow().indexed_groups.len()
    }

    pub(in crate::storage) fn multi_epoch_index_promotions(&self) -> usize {
        self.multi_epoch_cache.borrow().index_promotions
    }

    pub(in crate::storage) fn multi_epoch_retained_indexed_entries(&self) -> usize {
        self.multi_epoch_cache.borrow().retained_indexed_entries
    }

    pub(in crate::storage) fn multi_epoch_retained_indexed_cap(&self) -> usize {
        self.multi_epoch_retained_indexed_cap
    }

    pub(in crate::storage) fn multi_epoch_owner_order_group_count(&self) -> usize {
        self.owner_order_groups.len()
    }

    pub(in crate::storage) fn multi_epoch_order_first_owner_cache_count(&self) -> usize {
        self.multi_epoch_cache.borrow().order_sg_first_owner.len()
    }

    pub(in crate::storage) fn multi_epoch_order_first_owner_evictions(&self) -> usize {
        self.multi_epoch_cache.borrow().order_first_owner_evictions
    }

    pub(in crate::storage) fn multi_epoch_block_skip_hits(&self) -> usize {
        self.multi_epoch_cache.borrow().block_skip_hits
    }

    pub(in crate::storage) fn multi_epoch_block_excluded_count(&self) -> usize {
        self.multi_epoch_cache.borrow().block_sg_excluded.len()
    }

    pub(in crate::storage) fn multi_epoch_block_excluded_evictions(&self) -> usize {
        self.multi_epoch_cache.borrow().block_excluded_evictions
    }

    pub(in crate::storage) fn multi_epoch_owner_order_block_levels(&self) -> usize {
        self.owner_order_blocks.iter().map(Vec::len).sum()
    }

    pub(in crate::storage) fn multi_epoch_order_index_promotions(&self) -> usize {
        self.multi_epoch_cache.borrow().order_index_promotions
    }

    pub(in crate::storage) fn seg_memo_hits(&self) -> usize {
        self.multi_epoch_cache.borrow().seg_memo_hits
    }

    pub(in crate::storage) fn seg_index_promotions(&self) -> usize {
        self.multi_epoch_cache.borrow().seg_index_promotions
    }

    pub(in crate::storage) fn seg_retained_index_entries(&self) -> usize {
        self.multi_epoch_cache.borrow().retained_seg_index_entries
    }

    pub(in crate::storage) fn seg_index_retained_cap(&self) -> usize {
        self.seg_index_retained_cap
    }

    pub(in crate::storage) fn seg_index_evictions(&self) -> usize {
        self.multi_epoch_cache.borrow().seg_index_evictions
    }

    pub(in crate::storage) fn is_seg_group_resident(
        &self,
        generation_index: usize,
        lifecycle_segment: usize,
    ) -> bool {
        let Some(&group_id) = self
            .layer_segment_owner_group
            .get(&(generation_index, lifecycle_segment))
        else {
            return false;
        };
        self.multi_epoch_cache
            .borrow()
            .seg_group_indexes
            .contains_key(&group_id)
    }

    pub(in crate::storage) fn multi_epoch_retained_indexed_order_entries(&self) -> usize {
        self.multi_epoch_cache
            .borrow()
            .retained_indexed_order_entries
    }

    pub(in crate::storage) fn multi_epoch_order_index_evictions(&self) -> usize {
        self.multi_epoch_cache.borrow().order_index_evictions
    }

    pub(in crate::storage) fn multi_epoch_indexed_order_ids(&self) -> Vec<usize> {
        self.multi_epoch_cache
            .borrow()
            .indexed_orders_order
            .iter()
            .copied()
            .collect()
    }

    pub(in crate::storage) fn multi_epoch_epoch_order_id(&self, epoch: usize) -> Option<usize> {
        self.epoch_owner_order.get(&epoch).copied()
    }

    pub(in crate::storage) fn set_multi_epoch_memo_cap_for_test(&mut self, cap: usize) {
        self.multi_epoch_memo_cap = cap;
    }
}

/// Resolves the earliest matching owner episode in `owner_order_groups[order_id]` for every
/// summary group present in that order in one signature-deduplicated forward pass.
/// Total work is strictly bounded by `ordered_eps.len() + 2 * unique_sig_sg_total` (and stops
/// immediately once every reachable summary group in `known_group_sgs` is resolved).
fn promote_owner_order(
    sets: &SupersededCompletionSets,
    order_id: usize,
    known_group_sgs: Option<&BTreeMap<usize, CompactGroupMatch>>,
) -> BTreeMap<usize, usize> {
    let ordered_eps = &sets.owner_order_groups[order_id];
    let mut order_first: BTreeMap<usize, usize> = BTreeMap::new();
    let mut seen_sigs: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut unresolved: Option<std::collections::BTreeSet<usize>> =
        known_group_sgs.map(|map| map.keys().copied().collect());
    for &ep_id in ordered_eps {
        #[cfg(test)]
        CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
        let Some(&sig_id) = sets.episode_sg_sig.get(&ep_id) else {
            continue;
        };
        if !seen_sigs.insert(sig_id) {
            continue;
        }
        let sig = &sets.sg_signatures[sig_id];
        if let Some(remaining) = unresolved.as_mut() {
            if remaining.len().saturating_mul(4) < sig.len() {
                remaining.retain(|&ep_sg_id| {
                    #[cfg(test)]
                    CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                    if sig.binary_search(&ep_sg_id).is_ok() {
                        order_first.insert(ep_sg_id, ep_id);
                        false
                    } else {
                        true
                    }
                });
            } else {
                for &ep_sg_id in sig {
                    #[cfg(test)]
                    CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                    if remaining.remove(&ep_sg_id) {
                        order_first.insert(ep_sg_id, ep_id);
                    }
                }
            }
            if remaining.is_empty() {
                break;
            }
        } else {
            for &ep_sg_id in sig {
                #[cfg(test)]
                CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                order_first.entry(ep_sg_id).or_insert(ep_id);
            }
        }
    }
    order_first
}

/// Returns the 0-based lifecycle segment index (count of `"reopened"` events
/// at or before each position) for every event in a restored history slice,
/// in O(events.len()) time.
pub(crate) fn restored_event_lifecycle_segments(
    events: &[crate::WorkGraphSnapshotEvent],
) -> Vec<usize> {
    let mut segment = 0usize;
    events
        .iter()
        .map(|event| {
            if event.kind == "reopened" {
                segment = segment.saturating_add(1);
            }
            segment
        })
        .collect()
}

/// Whether a restored history event is a completion checkpoint whose prose was
/// superseded by a later shared text correction of that exact completion episode
/// (or of a superseded completion owning that restored generation's lifecycle
/// epoch from `first_gen` forward when untagged).
pub(crate) fn is_superseded_restored_checkpoint(
    event: &crate::WorkGraphSnapshotEvent,
    generation_index: usize,
    lifecycle_segment: usize,
    sets: &SupersededCompletionSets,
) -> bool {
    if !event.completion_checkpoint {
        return false;
    }
    let Some(reason) = event.reason.as_deref() else {
        return false;
    };
    #[cfg(test)]
    CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
    let Some(&summary_id) = sets.summary_intern.get(reason) else {
        return false;
    };
    let Some(&epoch_base) = sets.generation_epoch_base.get(&generation_index) else {
        return false;
    };
    let epoch = epoch_base.saturating_add(lifecycle_segment);
    let explicit_decision: Option<bool> = if let Some(owners) = sets
        .layer_segment_owners
        .get(&(generation_index, lifecycle_segment))
    {
        if owners.len() == 1 {
            let sole_ep = owners[0];
            (event.completion_episode == Some(sole_ep)).then(|| {
                sets.episode_summary_ids
                    .get(&sole_ep)
                    .is_some_and(|old_summaries| old_summaries.contains(&summary_id))
            })
        } else {
            // Multiple distinct episodes have replayed completions or markers in
            // this exact `(generation_index, lifecycle_segment)`: provenance is
            // ambiguous, so never trust a tag to bypass any co-owner's
            // superseded summary. For tiny candidate sets (<= 2), probe directly;
            // otherwise use the active-segment index, which caches per-summary
            // results and promotes to the exact co-owner summary union once
            // probe work reaches the segment's co-owner summary budget.
            let seg_key = (generation_index, lifecycle_segment);
            let summary_eps = &sets.summary_all_eps[summary_id];
            let smaller_len = owners.len().min(summary_eps.len());
            let direct_probe = || {
                if summary_eps.len() <= owners.len() {
                    let mut found = false;
                    for &ep in summary_eps {
                        #[cfg(test)]
                        CHECKPOINT_LOOKUP_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        if sets.layer_segment_owner_set.contains(&(
                            generation_index,
                            lifecycle_segment,
                            ep,
                        )) {
                            found = true;
                            break;
                        }
                    }
                    found
                } else {
                    let mut found = false;
                    for &ep in owners {
                        #[cfg(test)]
                        CHECKPOINT_LOOKUP_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        if sets
                            .episode_summary_ids
                            .get(&ep)
                            .is_some_and(|old_summaries| old_summaries.contains(&summary_id))
                        {
                            found = true;
                            break;
                        }
                    }
                    found
                }
            };
            let matched = if smaller_len <= 2 {
                direct_probe()
            } else if let Some(owner_group_id) =
                sets.layer_segment_owner_group.get(&seg_key).copied()
            {
                let summary_sig_id = sets.summary_all_eps_sig[summary_id];
                let cap = sets.seg_index_retained_cap;
                let mut cache = sets.multi_epoch_cache.borrow_mut();
                if !cache.seg_group_indexes.contains_key(&owner_group_id) {
                    let owner_summary_budget = sets.layer_owner_group_budget[owner_group_id];
                    let index = if owner_summary_budget <= smaller_len {
                        let mut union = std::collections::HashSet::new();
                        for &ep in owners {
                            if let Some(sigs) = sets.episode_multi_ep_sigs.get(&ep) {
                                for &sig_id in sigs {
                                    #[cfg(test)]
                                    CHECKPOINT_LOOKUP_STEPS.with(|steps| {
                                        steps.set(steps.get().saturating_add(1));
                                    });
                                    union.insert(sig_id);
                                }
                            }
                        }
                        ActiveSegmentSummaryIndex::Materialized(union)
                    } else {
                        ActiveSegmentSummaryIndex::Memo {
                            results: std::collections::HashMap::new(),
                            probe_work: 0,
                            owner_summary_budget,
                        }
                    };
                    let new_weight = index.weight();
                    cache.evict_seg_groups_to_fit(new_weight, owner_group_id, cap);
                    cache.seg_group_indexes.insert(owner_group_id, index);
                    cache.seg_group_order.push_back(owner_group_id);
                    cache.retained_seg_index_entries =
                        cache.retained_seg_index_entries.saturating_add(new_weight);
                }
                let mut memo_hit = false;
                let mut promoted = false;
                let mut weight_delta_add = 0usize;
                let mut weight_delta_sub = 0usize;
                let found = {
                    let active_index = cache
                        .seg_group_indexes
                        .get_mut(&owner_group_id)
                        .expect("owner-group segment index inserted above");
                    match active_index {
                        ActiveSegmentSummaryIndex::Materialized(union) => {
                            union.contains(&summary_sig_id)
                        }
                        ActiveSegmentSummaryIndex::Memo {
                            results,
                            probe_work,
                            owner_summary_budget,
                        } => {
                            if let Some(&cached) = results.get(&summary_sig_id) {
                                memo_hit = true;
                                cached
                            } else if probe_work.saturating_add(smaller_len)
                                >= *owner_summary_budget
                            {
                                let old_weight = results.len().max(1);
                                let mut union = std::collections::HashSet::new();
                                for &ep in owners {
                                    if let Some(sigs) = sets.episode_multi_ep_sigs.get(&ep) {
                                        for &sig_id in sigs {
                                            #[cfg(test)]
                                            CHECKPOINT_LOOKUP_STEPS.with(|steps| {
                                                steps.set(steps.get().saturating_add(1));
                                            });
                                            union.insert(sig_id);
                                        }
                                    }
                                }
                                let found = union.contains(&summary_sig_id);
                                let new_weight = union.len().max(1);
                                if new_weight >= old_weight {
                                    weight_delta_add = new_weight - old_weight;
                                } else {
                                    weight_delta_sub = old_weight - new_weight;
                                }
                                *active_index = ActiveSegmentSummaryIndex::Materialized(union);
                                promoted = true;
                                found
                            } else {
                                let old_weight = results.len().max(1);
                                let mut probes_done = 0usize;
                                let found = if summary_eps.len() <= owners.len() {
                                    let mut hit = false;
                                    for &ep in summary_eps {
                                        probes_done = probes_done.saturating_add(1);
                                        #[cfg(test)]
                                        CHECKPOINT_LOOKUP_STEPS.with(|steps| {
                                            steps.set(steps.get().saturating_add(1));
                                        });
                                        if sets.layer_segment_owner_set.contains(&(
                                            generation_index,
                                            lifecycle_segment,
                                            ep,
                                        )) {
                                            hit = true;
                                            break;
                                        }
                                    }
                                    hit
                                } else {
                                    let mut hit = false;
                                    for &ep in owners {
                                        probes_done = probes_done.saturating_add(1);
                                        #[cfg(test)]
                                        CHECKPOINT_LOOKUP_STEPS.with(|steps| {
                                            steps.set(steps.get().saturating_add(1));
                                        });
                                        if sets.episode_summary_ids.get(&ep).is_some_and(
                                            |old_summaries| old_summaries.contains(&summary_id),
                                        ) {
                                            hit = true;
                                            break;
                                        }
                                    }
                                    hit
                                };
                                *probe_work = probe_work.saturating_add(probes_done);
                                results.insert(summary_sig_id, found);
                                let new_weight = results.len().max(1);
                                weight_delta_add = new_weight.saturating_sub(old_weight);
                                found
                            }
                        }
                    }
                };
                if weight_delta_sub > 0 {
                    cache.retained_seg_index_entries = cache
                        .retained_seg_index_entries
                        .saturating_sub(weight_delta_sub);
                } else if weight_delta_add > 0 {
                    cache.evict_seg_groups_to_fit(weight_delta_add, owner_group_id, cap);
                    cache.retained_seg_index_entries = cache
                        .retained_seg_index_entries
                        .saturating_add(weight_delta_add);
                }
                #[cfg(test)]
                {
                    if memo_hit {
                        cache.seg_memo_hits = cache.seg_memo_hits.saturating_add(1);
                    }
                    if promoted {
                        cache.seg_index_promotions = cache.seg_index_promotions.saturating_add(1);
                    }
                }
                let _ = (memo_hit, promoted);
                found
            } else {
                direct_probe()
            };
            if matched { Some(true) } else { None }
        }
    } else {
        event
            .completion_episode
            .filter(|&ep| {
                let Some(&first_gen) = sets.episode_owned_epoch_first_gen.get(&(ep, epoch)) else {
                    return false;
                };
                let Some(owners) = sets.epoch_owner_first_gens.get(&epoch) else {
                    return false;
                };
                if generation_index < first_gen {
                    return sets.epoch_earliest_owner_gen.get(&epoch) == Some(&first_gen)
                        && owners.first().is_some_and(|&(g, _)| g == first_gen)
                        && owners.get(1).is_none_or(|&(g, _)| g != first_gen);
                }
                let count = owners.partition_point(|&(g, _)| g <= generation_index);
                let Some(idx) = count.checked_sub(1) else {
                    return false;
                };
                let latest_gen = owners[idx].0;
                latest_gen == first_gen && (idx == 0 || owners[idx - 1].0 != latest_gen)
            })
            .map(|ep_id| {
                sets.episode_summary_ids
                    .get(&ep_id)
                    .is_some_and(|old_summaries| old_summaries.contains(&summary_id))
            })
    };
    if let Some(decided) = explicit_decision {
        decided
    } else {
        if sets
            .epoch_summary_min_gen
            .get(&epoch)
            .and_then(|summaries| summaries.get(&summary_id))
            .is_some_and(|&min_gen| generation_index >= min_gen)
        {
            return true;
        }
        let Some(&group_id) = sets.epoch_owner_group.get(&epoch) else {
            return false;
        };
        let Some(&order_id) = sets.epoch_owner_order.get(&epoch) else {
            return false;
        };
        let Some(sg_id) = sets.summary_to_sg.get(summary_id).copied().flatten() else {
            return false;
        };
        let summary_eps = &sets.summary_groups[sg_id];
        {
            let cache = sets.multi_epoch_cache.borrow();
            if let Some(&first_ep) = cache.order_sg_first_owner.get(&(order_id, sg_id)) {
                return sets
                    .multi_epoch_owner_first_gen
                    .get(&(first_ep, epoch))
                    .is_some_and(|&first_gen| generation_index >= first_gen);
            }
            if let Some(order_map) = cache.indexed_orders.get(&order_id) {
                return order_map
                    .get(&sg_id)
                    .and_then(|&first_ep| sets.multi_epoch_owner_first_gen.get(&(first_ep, epoch)))
                    .is_some_and(|&first_gen| generation_index >= first_gen);
            }
        }
        let owners = &sets.owner_groups[group_id];
        let smaller_len = owners.len().min(summary_eps.len());
        let order_promote_threshold = sets.owner_order_groups[order_id]
            .len()
            .saturating_add(sets.owner_group_unique_sig_sg_total[group_id]);
        let try_promote_order =
            |cache_state: &mut MultiEpochCacheState| -> Option<(bool, Option<usize>)> {
                if cache_state
                    .order_probe_work
                    .get(&order_id)
                    .copied()
                    .unwrap_or(0)
                    < order_promote_threshold
                {
                    return None;
                }
                let order_first =
                    promote_owner_order(sets, order_id, cache_state.indexed_groups.get(&group_id));
                let first_ep = order_first.get(&sg_id).copied();
                let matched = first_ep
                    .and_then(|ep| sets.multi_epoch_owner_first_gen.get(&(ep, epoch)))
                    .is_some_and(|&first_gen| generation_index >= first_gen);
                let fits_indexed = order_first.len() <= sets.multi_epoch_memo_cap;
                cache_state.insert_indexed_order(order_id, order_first, sets.multi_epoch_memo_cap);
                cache_state.order_probe_work.remove(&order_id);
                Some((matched, (!fits_indexed).then_some(first_ep).flatten()))
            };
        let resolve_dense = |cache_state: &mut MultiEpochCacheState| -> (bool, Option<usize>) {
            if let Some(promoted) = try_promote_order(cache_state) {
                return promoted;
            }
            let ordered_eps = &sets.owner_order_groups[order_id];
            let order_blocks = &sets.owner_order_blocks[order_id];
            let n = ordered_eps.len();
            let mut pos = 0usize;
            let mut scan_steps = 0usize;
            let mut first_ep: Option<usize> = None;
            let mut min_gen: Option<usize> = None;
            while pos < n {
                let ep_id = ordered_eps[pos];
                scan_steps = scan_steps.saturating_add(1);
                #[cfg(test)]
                CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                if sets
                    .episode_summary_ids
                    .get(&ep_id)
                    .is_some_and(|old_ids| old_ids.contains(&summary_id))
                {
                    first_ep = Some(ep_id);
                    min_gen = sets
                        .multi_epoch_owner_first_gen
                        .get(&(ep_id, epoch))
                        .copied();
                    break;
                }
                let mut skipped = 1usize;
                if cache_state.max_excluded_block_len >= 4
                    && !order_blocks.is_empty()
                    && pos.is_multiple_of(4)
                {
                    let align_max = if pos == 0 {
                        cache_state.max_excluded_block_len
                    } else {
                        pos.isolate_lowest_one()
                            .min(cache_state.max_excluded_block_len)
                    };
                    let mut max_level = 0usize;
                    while max_level + 1 < order_blocks.len()
                        && (4usize << (max_level + 1)) <= align_max
                        && pos + (4usize << (max_level + 1)) <= n
                    {
                        max_level += 1;
                    }
                    let mut level = max_level;
                    loop {
                        let block_len = 4usize << level;
                        let chunk = pos >> (level + 2);
                        if block_len <= align_max
                            && let Some(&bid) = order_blocks[level].get(chunk)
                        {
                            #[cfg(test)]
                            CHECKPOINT_LOOKUP_STEPS
                                .with(|steps| steps.set(steps.get().saturating_add(1)));
                            if cache_state.block_sg_excluded.contains(&(bid, sg_id)) {
                                #[cfg(test)]
                                {
                                    cache_state.block_skip_hits =
                                        cache_state.block_skip_hits.saturating_add(1);
                                }
                                skipped = block_len;
                                break;
                            }
                        }
                        if level == 0 {
                            break;
                        }
                        level -= 1;
                    }
                }
                pos += skipped;
                // Every owner in `[0..pos)` is now proven excluded from `sg_id`. Record completed
                // pre-interned aligned power-of-2 blocks (O(1) array index, zero copying/sorting)
                // so distinct orders sharing those excluded prefix sets skip them in O(log L)
                // block checks.
                if skipped == 1 && !order_blocks.is_empty() && pos >= 4 && pos.is_multiple_of(4) {
                    let max_align = pos.isolate_lowest_one();
                    for (level, level_blocks) in order_blocks.iter().enumerate() {
                        let block_len = 4usize << level;
                        if block_len > max_align {
                            break;
                        }
                        let chunk = (pos >> (level + 2)) - 1;
                        if let Some(&bid) = level_blocks.get(chunk) {
                            cache_state.insert_block_excluded(
                                (bid, sg_id),
                                block_len,
                                sets.multi_epoch_memo_cap,
                            );
                        }
                    }
                } else if skipped > 1
                    && !order_blocks.is_empty()
                    && pos >= 8
                    && pos.is_power_of_two()
                    && skipped < pos
                {
                    let level = (pos.trailing_zeros() as usize).saturating_sub(2);
                    if let Some(&bid) = order_blocks.get(level).and_then(|lvl| lvl.first()) {
                        cache_state.insert_block_excluded(
                            (bid, sg_id),
                            pos,
                            sets.multi_epoch_memo_cap,
                        );
                    }
                }
            }
            let work = cache_state.order_probe_work.entry(order_id).or_insert(0);
            *work = work.saturating_add(scan_steps);
            (
                min_gen.is_some_and(|first_gen| generation_index >= first_gen),
                first_ep,
            )
        };
        let resolve_non_dense = |matched: &CompactGroupMatch,
                                 cache_state: &mut MultiEpochCacheState|
         -> (bool, Option<usize>) {
            match matched {
                CompactGroupMatch::Empty => (false, None),
                CompactGroupMatch::One(ep_id) => (
                    sets.multi_epoch_owner_first_gen
                        .get(&(*ep_id, epoch))
                        .is_some_and(|&first_gen| generation_index >= first_gen),
                    None,
                ),
                CompactGroupMatch::AllOwners => (
                    sets.epoch_min_first_gen
                        .get(&epoch)
                        .is_some_and(|&first_gen| generation_index >= first_gen),
                    None,
                ),
                CompactGroupMatch::Few(eps, len) => {
                    let mut min_gen: Option<usize> = None;
                    for &ep_id in &eps[..usize::from(*len)] {
                        #[cfg(test)]
                        CHECKPOINT_LOOKUP_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        if let Some(&first_gen) =
                            sets.multi_epoch_owner_first_gen.get(&(ep_id, epoch))
                        {
                            min_gen = Some(min_gen.map_or(first_gen, |m| m.min(first_gen)));
                        }
                    }
                    (
                        min_gen.is_some_and(|first_gen| generation_index >= first_gen),
                        None,
                    )
                }
                CompactGroupMatch::Dense => {
                    debug_assert!(false, "Dense should be routed to resolve_dense");
                    resolve_dense(cache_state)
                }
                CompactGroupMatch::AllSummary => {
                    if let Some(promoted) = try_promote_order(cache_state) {
                        return promoted;
                    }
                    let mut best: Option<(usize, usize)> = None;
                    for &ep_id in summary_eps {
                        #[cfg(test)]
                        CHECKPOINT_LOOKUP_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        if let Some(&first_gen) =
                            sets.multi_epoch_owner_first_gen.get(&(ep_id, epoch))
                            && best.is_none_or(|best_pair| (first_gen, ep_id) < best_pair)
                        {
                            best = Some((first_gen, ep_id));
                        }
                    }
                    let work = cache_state.order_probe_work.entry(order_id).or_insert(0);
                    *work = work.saturating_add(summary_eps.len());
                    (
                        best.is_some_and(|(first_gen, _)| generation_index >= first_gen),
                        best.map(|(_, ep_id)| ep_id),
                    )
                }
                CompactGroupMatch::Subset(eps) => {
                    if let Some(promoted) = try_promote_order(cache_state) {
                        return promoted;
                    }
                    let mut best: Option<(usize, usize)> = None;
                    for &ep_id in eps {
                        #[cfg(test)]
                        CHECKPOINT_LOOKUP_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        if let Some(&first_gen) =
                            sets.multi_epoch_owner_first_gen.get(&(ep_id, epoch))
                            && best.is_none_or(|best_pair| (first_gen, ep_id) < best_pair)
                        {
                            best = Some((first_gen, ep_id));
                        }
                    }
                    let work = cache_state.order_probe_work.entry(order_id).or_insert(0);
                    *work = work.saturating_add(eps.len());
                    (
                        best.is_some_and(|(first_gen, _)| generation_index >= first_gen),
                        best.map(|(_, ep_id)| ep_id),
                    )
                }
            }
        };

        // 1. Check learned (owner_group, summary_group) memo first (preserved
        //    across indexed_groups FIFO evictions under multi_epoch_memo_cap) and
        //    active promoted group index keyed by summary_group_id (recording
        //    queried high-fanout indexed outcomes into og_sg_cache).
        {
            let mut cache_state = sets.multi_epoch_cache.borrow_mut();
            if let Some(cached) = cache_state.og_sg_cache.get(&(group_id, sg_id)).cloned() {
                let (matched, cache_first_ep) = if matches!(cached, CompactGroupMatch::Dense) {
                    resolve_dense(&mut cache_state)
                } else {
                    resolve_non_dense(&cached, &mut cache_state)
                };
                if let Some(first_ep) = cache_first_ep {
                    cache_state.insert_order_first_owner(
                        (order_id, sg_id),
                        first_ep,
                        sets.multi_epoch_memo_cap,
                    );
                }
                return matched;
            }
            if let Some(indexed) = cache_state.indexed_groups.get(&group_id) {
                let outcome = indexed
                    .get(&sg_id)
                    .cloned()
                    .unwrap_or(CompactGroupMatch::Empty);
                let (matched, cache_first_ep) = if matches!(outcome, CompactGroupMatch::Dense) {
                    resolve_dense(&mut cache_state)
                } else {
                    resolve_non_dense(&outcome, &mut cache_state)
                };
                if smaller_len > MULTI_EPOCH_PAIR_CACHE_THRESHOLD {
                    cache_state.insert_memo((group_id, sg_id), outcome, sets.multi_epoch_memo_cap);
                }
                if let Some(first_ep) = cache_first_ep {
                    cache_state.insert_order_first_owner(
                        (order_id, sg_id),
                        first_ep,
                        sets.multi_epoch_memo_cap,
                    );
                }
                return matched;
            }
        }

        if smaller_len > MULTI_EPOCH_PAIR_CACHE_THRESHOLD {
            let mut cache_state = sets.multi_epoch_cache.borrow_mut();
            // Amortized 2-competitive promotion keyed by deduplicated (owner_group_id,
            // summary_group_id): building the group's sg_id -> CompactGroupMatch index
            // costs |owners| + owner_group_sg_total <= 2 * owner_group_sg_total, collapses
            // identical summary groups to one entry, stores usize IDs only, and is globally
            // capped to multi_epoch_retained_indexed_cap weighted entries via FIFO eviction.
            let owner_sg_total = sets.owner_group_sg_total[group_id];
            let prior_probe_work = cache_state
                .group_probe_work
                .get(&group_id)
                .copied()
                .unwrap_or(0);
            if prior_probe_work.saturating_add(smaller_len) >= owner_sg_total {
                let mut acc_by_sg: BTreeMap<usize, MatchAccumulator> = BTreeMap::new();
                for &ep_id in owners {
                    #[cfg(test)]
                    CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                    if let Some(sg_ids) = sets.episode_sg_ids.get(&ep_id) {
                        for &ep_sg_id in sg_ids {
                            #[cfg(test)]
                            CHECKPOINT_LOOKUP_STEPS
                                .with(|steps| steps.set(steps.get().saturating_add(1)));
                            acc_by_sg
                                .entry(ep_sg_id)
                                .or_insert_with(MatchAccumulator::new)
                                .push(ep_id);
                        }
                    }
                }
                let sg_matches: BTreeMap<usize, CompactGroupMatch> = acc_by_sg
                    .into_iter()
                    .map(|(ep_sg_id, acc)| {
                        let sg_len = sets.summary_groups[ep_sg_id].len();
                        (ep_sg_id, acc.finish(owners.len(), sg_len))
                    })
                    .collect();
                let new_entries: usize = sg_matches
                    .values()
                    .map(CompactGroupMatch::weight)
                    .fold(0usize, usize::saturating_add);
                while cache_state
                    .retained_indexed_entries
                    .saturating_add(new_entries)
                    > sets.multi_epoch_retained_indexed_cap
                {
                    let Some(evict_group) = cache_state.indexed_order.pop_front() else {
                        break;
                    };
                    if let Some(old_map) = cache_state.indexed_groups.remove(&evict_group) {
                        let old_entries: usize = old_map
                            .values()
                            .map(CompactGroupMatch::weight)
                            .fold(0usize, usize::saturating_add);
                        cache_state.retained_indexed_entries = cache_state
                            .retained_indexed_entries
                            .saturating_sub(old_entries);
                    }
                }
                let outcome = sg_matches
                    .get(&sg_id)
                    .cloned()
                    .unwrap_or(CompactGroupMatch::Empty);
                cache_state.group_probe_work.remove(&group_id);
                cache_state.indexed_groups.insert(group_id, sg_matches);
                cache_state.indexed_order.push_back(group_id);
                cache_state.retained_indexed_entries = cache_state
                    .retained_indexed_entries
                    .saturating_add(new_entries);
                #[cfg(test)]
                {
                    cache_state.index_promotions = cache_state.index_promotions.saturating_add(1);
                }
                let (result, cache_first_ep) = if matches!(outcome, CompactGroupMatch::Dense) {
                    resolve_dense(&mut cache_state)
                } else {
                    resolve_non_dense(&outcome, &mut cache_state)
                };
                cache_state.insert_memo((group_id, sg_id), outcome, sets.multi_epoch_memo_cap);
                if let Some(first_ep) = cache_first_ep {
                    cache_state.insert_order_first_owner(
                        (order_id, sg_id),
                        first_ep,
                        sets.multi_epoch_memo_cap,
                    );
                }
                return result;
            }
        }
        let mut acc = MatchAccumulator::new();
        let mut best: Option<(usize, usize)> = None;
        if summary_eps.len() <= owners.len() {
            for &ep_id in summary_eps {
                #[cfg(test)]
                CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                if let Some(&first_gen) = sets.multi_epoch_owner_first_gen.get(&(ep_id, epoch)) {
                    acc.push(ep_id);
                    if best.is_none_or(|best_pair| (first_gen, ep_id) < best_pair) {
                        best = Some((first_gen, ep_id));
                    }
                }
            }
        } else {
            for &ep_id in owners {
                #[cfg(test)]
                CHECKPOINT_LOOKUP_STEPS.with(|steps| steps.set(steps.get().saturating_add(1)));
                if sets
                    .episode_summary_ids
                    .get(&ep_id)
                    .is_some_and(|old_ids| old_ids.contains(&summary_id))
                    && let Some(&first_gen) = sets.multi_epoch_owner_first_gen.get(&(ep_id, epoch))
                {
                    acc.push(ep_id);
                    if best.is_none_or(|best_pair| (first_gen, ep_id) < best_pair) {
                        best = Some((first_gen, ep_id));
                    }
                }
            }
        }
        if smaller_len > MULTI_EPOCH_PAIR_CACHE_THRESHOLD {
            let compact = acc.finish(owners.len(), summary_eps.len());
            let cache_order_first = matches!(
                compact,
                CompactGroupMatch::Dense
                    | CompactGroupMatch::AllSummary
                    | CompactGroupMatch::Subset(_)
            );
            let mut cache_state = sets.multi_epoch_cache.borrow_mut();
            cache_state.insert_memo((group_id, sg_id), compact, sets.multi_epoch_memo_cap);
            let work = cache_state.group_probe_work.entry(group_id).or_insert(0);
            *work = work.saturating_add(smaller_len);
            if let Some((_, first_ep)) = best
                && cache_order_first
            {
                cache_state.insert_order_first_owner(
                    (order_id, sg_id),
                    first_ep,
                    sets.multi_epoch_memo_cap,
                );
            }
        }
        best.is_some_and(|(first_gen, _)| generation_index >= first_gen)
    }
}

fn superseded_completion_sets_from_episodes(
    episodes: &[CompletionEpisode],
    generation_epoch_base: BTreeMap<usize, usize>,
) -> SupersededCompletionSets {
    let mut generations = std::collections::BTreeSet::new();
    let mut summary_intern: BTreeMap<String, usize> = BTreeMap::new();
    let mut summary_all_eps: Vec<Vec<usize>> = Vec::new();
    let mut layer_segment_owners: std::collections::HashMap<(usize, usize), Vec<usize>> =
        std::collections::HashMap::new();
    let mut layer_segment_owner_set: std::collections::HashSet<(usize, usize, usize)> =
        std::collections::HashSet::new();
    let mut episode_owned_epoch_first_gen: std::collections::HashMap<(usize, usize), usize> =
        std::collections::HashMap::new();
    let mut epoch_earliest_owner_gen: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut epoch_owner_first_gens: std::collections::HashMap<usize, Vec<(usize, usize)>> =
        std::collections::HashMap::new();
    #[cfg(test)]
    let mut episode_summaries = BTreeMap::new();
    let mut episode_summary_ids: BTreeMap<usize, std::collections::BTreeSet<usize>> =
        BTreeMap::new();
    let mut epoch_summary_min_gen: BTreeMap<usize, BTreeMap<usize, usize>> = BTreeMap::new();
    let mut epoch_owner_eps: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut epoch_owners_by_first_gen: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    let mut epoch_min_first_gen: BTreeMap<usize, usize> = BTreeMap::new();
    let mut multi_epoch_ep_ids: Vec<usize> = Vec::new();
    let mut multi_epoch_retained_indexed_cap = 0usize;
    let mut multi_epoch_summary_episodes: Vec<Vec<usize>> = Vec::new();
    let mut multi_epoch_owner_first_gen: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut marker_classifications = BTreeMap::new();
    for (idx, episode) in episodes.iter().enumerate() {
        let Some(last) = episode.revisions.last() else {
            continue;
        };
        let ep_id = episode.episode_id(idx);
        for &(gen_idx, seg) in &episode.restored_layer_segments {
            if layer_segment_owner_set.insert((gen_idx, seg, ep_id)) {
                layer_segment_owners
                    .entry((gen_idx, seg))
                    .or_default()
                    .push(ep_id);
            }
        }
        for (&epoch, &first_gen) in &episode.restored_owned_epochs {
            episode_owned_epoch_first_gen
                .entry((ep_id, epoch))
                .and_modify(|min_gen| *min_gen = (*min_gen).min(first_gen))
                .or_insert(first_gen);
            epoch_earliest_owner_gen
                .entry(epoch)
                .and_modify(|min_gen| *min_gen = (*min_gen).min(first_gen))
                .or_insert(first_gen);
        }
        let original_summary = &episode.revisions[0].summary;
        let mut seen_non_original = false;
        for (_, generation_index, event_idx, summary) in &episode.restored_marker_events {
            let is_original = !seen_non_original && summary == original_summary;
            if summary != original_summary {
                seen_non_original = true;
            }
            let class = if summary != &last.summary {
                if is_original {
                    RestoredMarkerClassification::SupersededOriginal
                } else {
                    RestoredMarkerClassification::SupersededEdit
                }
            } else if is_original && episode.revisions.len() >= 2 {
                RestoredMarkerClassification::Original
            } else {
                RestoredMarkerClassification::SharedEdit
            };
            marker_classifications.insert((*generation_index, *event_idx), class);
        }
        for (_, generation, summary) in &episode.restored_layers {
            if summary != &last.summary {
                generations.insert(*generation);
            }
        }
        let mut old_ids = std::collections::BTreeSet::new();
        #[cfg(test)]
        let mut old_strings = std::collections::BTreeSet::new();
        for entry in &episode.revisions {
            if entry.summary != last.summary {
                let sid = if let Some(&existing) = summary_intern.get(&entry.summary) {
                    existing
                } else {
                    let id = summary_intern.len();
                    summary_intern.insert(entry.summary.clone(), id);
                    summary_all_eps.push(Vec::new());
                    multi_epoch_summary_episodes.push(Vec::new());
                    id
                };
                old_ids.insert(sid);
                #[cfg(test)]
                old_strings.insert(entry.summary.clone());
            }
        }
        if !old_ids.is_empty() {
            let ep_id = episode.episode_id(idx);
            for &sid in &old_ids {
                summary_all_eps[sid].push(ep_id);
            }
            if episode.restored_owned_epochs.len() == 1 {
                if let Some((&sole_epoch, &first_gen)) = episode.restored_owned_epochs.iter().next()
                {
                    let epoch_map = epoch_summary_min_gen.entry(sole_epoch).or_default();
                    for &sid in &old_ids {
                        #[cfg(test)]
                        SUPERSEDED_INDEX_BUILD_STEPS
                            .with(|steps| steps.set(steps.get().saturating_add(1)));
                        epoch_map
                            .entry(sid)
                            .and_modify(|min_gen| *min_gen = (*min_gen).min(first_gen))
                            .or_insert(first_gen);
                    }
                }
            } else if episode.restored_owned_epochs.len() > 1 {
                let old_len = old_ids.len();
                multi_epoch_ep_ids.push(ep_id);
                multi_epoch_retained_indexed_cap =
                    multi_epoch_retained_indexed_cap.saturating_add(old_len);
                for (&epoch, &first_gen) in &episode.restored_owned_epochs {
                    #[cfg(test)]
                    SUPERSEDED_INDEX_BUILD_STEPS
                        .with(|steps| steps.set(steps.get().saturating_add(1)));
                    epoch_owner_eps.entry(epoch).or_default().push(ep_id);
                    epoch_owners_by_first_gen
                        .entry(epoch)
                        .or_default()
                        .push((first_gen, ep_id));
                    epoch_min_first_gen
                        .entry(epoch)
                        .and_modify(|min_gen| *min_gen = (*min_gen).min(first_gen))
                        .or_insert(first_gen);
                    multi_epoch_owner_first_gen
                        .entry((ep_id, epoch))
                        .and_modify(|min_gen| *min_gen = (*min_gen).min(first_gen))
                        .or_insert(first_gen);
                }
                for &sid in &old_ids {
                    #[cfg(test)]
                    SUPERSEDED_INDEX_BUILD_STEPS
                        .with(|steps| steps.set(steps.get().saturating_add(1)));
                    multi_epoch_summary_episodes[sid].push(ep_id);
                }
            }
            episode_summary_ids.insert(ep_id, old_ids);
            #[cfg(test)]
            episode_summaries.insert(ep_id, old_strings);
        }
    }
    let mut sg_by_eps: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
    let mut summary_groups: Vec<Vec<usize>> = Vec::new();
    let mut summary_to_sg: Vec<Option<usize>> = vec![None; multi_epoch_summary_episodes.len()];
    for (sid, mut eps) in multi_epoch_summary_episodes.into_iter().enumerate() {
        if eps.is_empty() {
            continue;
        }
        eps.sort_unstable();
        #[cfg(test)]
        SUPERSEDED_INDEX_BUILD_STEPS.with(|steps| steps.set(steps.get().saturating_add(eps.len())));
        let sg_id = if let Some(&existing) = sg_by_eps.get(&eps) {
            existing
        } else {
            let id = summary_groups.len();
            sg_by_eps.insert(eps.clone(), id);
            summary_groups.push(eps);
            id
        };
        summary_to_sg[sid] = Some(sg_id);
    }
    let mut episode_sg_ids: BTreeMap<usize, std::collections::BTreeSet<usize>> = BTreeMap::new();
    let mut sig_by_sgs: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
    let mut sg_signatures: Vec<Vec<usize>> = Vec::new();
    let mut episode_sg_sig: BTreeMap<usize, usize> = BTreeMap::new();
    for ep_id in multi_epoch_ep_ids {
        if let Some(old_ids) = episode_summary_ids.get(&ep_id) {
            let sg_set: std::collections::BTreeSet<usize> = old_ids
                .iter()
                .filter_map(|&sid| summary_to_sg[sid])
                .collect();
            if !sg_set.is_empty() {
                let sig_vec: Vec<usize> = sg_set.iter().copied().collect();
                let sig_id = if let Some(&existing) = sig_by_sgs.get(&sig_vec) {
                    existing
                } else {
                    let id = sg_signatures.len();
                    sig_by_sgs.insert(sig_vec.clone(), id);
                    sg_signatures.push(sig_vec);
                    id
                };
                episode_sg_sig.insert(ep_id, sig_id);
            }
            episode_sg_ids.insert(ep_id, sg_set);
        }
    }
    let mut order_by_eps: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
    let mut owner_order_groups: Vec<Vec<usize>> = Vec::new();
    let mut epoch_owner_order: BTreeMap<usize, usize> = BTreeMap::new();
    for (epoch, mut ordered) in epoch_owners_by_first_gen {
        ordered.sort_unstable();
        let ordered_eps: Vec<usize> = ordered.into_iter().map(|(_, ep_id)| ep_id).collect();
        #[cfg(test)]
        SUPERSEDED_INDEX_BUILD_STEPS
            .with(|steps| steps.set(steps.get().saturating_add(ordered_eps.len())));
        let order_id = if let Some(&existing) = order_by_eps.get(&ordered_eps) {
            existing
        } else {
            let id = owner_order_groups.len();
            order_by_eps.insert(ordered_eps.clone(), id);
            owner_order_groups.push(ordered_eps);
            id
        };
        epoch_owner_order.insert(epoch, order_id);
    }
    // Pre-intern aligned power-of-2 owner-order prefix blocks (sizes 4, 8, 16, ... with
    // `2 * block_len < order.len()`) once at build time via level-by-level bottom-up sorted
    // merges. An order of length `n` can reach `CompactGroupMatch::Dense` when `n > 8` and
    // `max_sg_len * 2 > n` (i.e. `max_sg_len >= floor(n / 2) + 1`, since `MatchAccumulator::finish`
    // classifies exact-majority matches as `Dense` before `AllSummary`); skip all ineligible
    // orders, and intern one block size at a time with globally unique block IDs so peak temporary
    // scratch stays linear O(S).
    let max_sg_len = summary_groups.iter().map(Vec::len).max().unwrap_or(0);
    let eligible_orders: Vec<usize> = owner_order_groups
        .iter()
        .enumerate()
        .filter_map(|(order_id, ordered_eps)| {
            let n = ordered_eps.len();
            (n > 8 && max_sg_len.saturating_mul(2) > n).then_some(order_id)
        })
        .collect();
    let mut owner_order_blocks: Vec<Vec<Vec<usize>>> = vec![Vec::new(); owner_order_groups.len()];
    if eligible_orders.len() >= 2 {
        let mut next_block_id = 0usize;
        let max_eligible_n = eligible_orders
            .iter()
            .map(|&order_id| owner_order_groups[order_id].len())
            .max()
            .unwrap_or(0);
        // Level 0 (block size 4): intern across eligible orders, then drop `level_intern`.
        let mut cur_sorted: Vec<Vec<Vec<usize>>> = Vec::with_capacity(eligible_orders.len());
        {
            let mut level_intern: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
            #[cfg(test)]
            let mut level_key_units = 0usize;
            for &order_id in &eligible_orders {
                let ordered_eps = &owner_order_groups[order_id];
                let chunk_count = ordered_eps.len() / 4;
                let mut sorted_chunks: Vec<Vec<usize>> = Vec::with_capacity(chunk_count);
                let mut base_block_ids: Vec<usize> = Vec::with_capacity(chunk_count);
                for chunk in ordered_eps.as_chunks::<4>().0 {
                    let mut sorted = chunk.to_vec();
                    sorted.sort_unstable();
                    #[cfg(test)]
                    SUPERSEDED_INDEX_BUILD_STEPS
                        .with(|steps| steps.set(steps.get().saturating_add(4)));
                    let bid = if let Some(&existing) = level_intern.get(&sorted) {
                        existing
                    } else {
                        let id = next_block_id;
                        next_block_id = next_block_id.saturating_add(1);
                        #[cfg(test)]
                        {
                            level_key_units = level_key_units.saturating_add(sorted.len());
                        }
                        level_intern.insert(sorted.clone(), id);
                        id
                    };
                    base_block_ids.push(bid);
                    sorted_chunks.push(sorted);
                }
                owner_order_blocks[order_id].push(base_block_ids);
                cur_sorted.push(sorted_chunks);
            }
            #[cfg(test)]
            BLOCK_INTERN_PEAK_KEY_UNITS.with(|peak| peak.set(peak.get().max(level_key_units)));
        }
        // Higher levels (block sizes 8, 16, ...): one `level_intern` per level, dropped before
        // advancing so scratch never accumulates across levels.
        let mut block_len = 8usize;
        while block_len.saturating_mul(2) < max_eligible_n {
            let mut level_intern: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
            #[cfg(test)]
            let mut level_key_units = 0usize;
            for (slot, &order_id) in eligible_orders.iter().enumerate() {
                if block_len.saturating_mul(2) >= owner_order_groups[order_id].len() {
                    cur_sorted[slot].clear();
                    continue;
                }
                let prev_sorted = std::mem::take(&mut cur_sorted[slot]);
                let pair_count = prev_sorted.len() / 2;
                let mut next_sorted: Vec<Vec<usize>> = Vec::with_capacity(pair_count);
                let mut level_ids: Vec<usize> = Vec::with_capacity(pair_count);
                for pair in prev_sorted.as_chunks::<2>().0 {
                    let left = &pair[0];
                    let right = &pair[1];
                    let mut merged = Vec::with_capacity(left.len() + right.len());
                    let (mut i, mut j) = (0usize, 0usize);
                    while i < left.len() && j < right.len() {
                        if left[i] <= right[j] {
                            merged.push(left[i]);
                            i += 1;
                        } else {
                            merged.push(right[j]);
                            j += 1;
                        }
                    }
                    merged.extend_from_slice(&left[i..]);
                    merged.extend_from_slice(&right[j..]);
                    #[cfg(test)]
                    SUPERSEDED_INDEX_BUILD_STEPS
                        .with(|steps| steps.set(steps.get().saturating_add(merged.len())));
                    let bid = if let Some(&existing) = level_intern.get(&merged) {
                        existing
                    } else {
                        let id = next_block_id;
                        next_block_id = next_block_id.saturating_add(1);
                        #[cfg(test)]
                        {
                            level_key_units = level_key_units.saturating_add(merged.len());
                        }
                        level_intern.insert(merged.clone(), id);
                        id
                    };
                    level_ids.push(bid);
                    next_sorted.push(merged);
                }
                owner_order_blocks[order_id].push(level_ids);
                cur_sorted[slot] = next_sorted;
            }
            #[cfg(test)]
            BLOCK_INTERN_PEAK_KEY_UNITS.with(|peak| peak.set(peak.get().max(level_key_units)));
            block_len = block_len.saturating_mul(2);
        }
    }
    let mut group_by_owners: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
    let mut owner_groups: Vec<Vec<usize>> = Vec::new();
    let mut owner_group_sg_total: Vec<usize> = Vec::new();
    let mut owner_group_unique_sig_sg_total: Vec<usize> = Vec::new();
    let mut epoch_owner_group: BTreeMap<usize, usize> = BTreeMap::new();
    for (epoch, mut eps) in epoch_owner_eps {
        eps.sort_unstable();
        #[cfg(test)]
        SUPERSEDED_INDEX_BUILD_STEPS.with(|steps| steps.set(steps.get().saturating_add(eps.len())));
        let group_id = if let Some(&existing) = group_by_owners.get(&eps) {
            existing
        } else {
            let id = owner_groups.len();
            let mut sg_total = 0usize;
            let mut unique_sig_sg_total = 0usize;
            let mut seen_sigs = std::collections::BTreeSet::new();
            for &ep_id in &eps {
                if let Some(&sig_id) = episode_sg_sig.get(&ep_id) {
                    let sig_len = sg_signatures[sig_id].len();
                    sg_total = sg_total.saturating_add(sig_len);
                    if seen_sigs.insert(sig_id) {
                        unique_sig_sg_total = unique_sig_sg_total.saturating_add(sig_len);
                    }
                }
            }
            group_by_owners.insert(eps.clone(), id);
            owner_groups.push(eps);
            owner_group_sg_total.push(sg_total);
            owner_group_unique_sig_sg_total.push(unique_sig_sg_total);
            id
        };
        epoch_owner_group.insert(epoch, group_id);
    }
    let mut summary_sig_intern: std::collections::HashMap<Vec<usize>, usize> =
        std::collections::HashMap::new();
    let mut summary_all_eps_sig: Vec<usize> = Vec::with_capacity(summary_all_eps.len());
    let mut episode_multi_ep_sigs: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    for eps in &mut summary_all_eps {
        eps.sort_unstable();
        eps.dedup();
        let next_id = summary_sig_intern.len();
        let sig_id = *summary_sig_intern.entry(eps.clone()).or_insert(next_id);
        summary_all_eps_sig.push(sig_id);
        if eps.len() > 2 {
            for &ep in eps.iter() {
                episode_multi_ep_sigs.entry(ep).or_default().push(sig_id);
            }
        }
    }
    for sigs in episode_multi_ep_sigs.values_mut() {
        sigs.sort_unstable();
        sigs.dedup();
    }
    let mut layer_owner_group_intern: std::collections::HashMap<Vec<usize>, usize> =
        std::collections::HashMap::new();
    let mut layer_owner_group_budget: Vec<usize> = Vec::new();
    let mut layer_segment_owner_group: std::collections::HashMap<(usize, usize), usize> =
        std::collections::HashMap::new();
    for (&seg_key, owners) in &mut layer_segment_owners {
        owners.sort_unstable();
        owners.dedup();
        if owners.len() > 1 {
            let group_id = if let Some(&existing) = layer_owner_group_intern.get(owners.as_slice())
            {
                existing
            } else {
                let id = layer_owner_group_budget.len();
                let mut budget = 0usize;
                for &ep in owners.iter() {
                    #[cfg(test)]
                    SUPERSEDED_INDEX_BUILD_STEPS
                        .with(|steps| steps.set(steps.get().saturating_add(1)));
                    budget =
                        budget.saturating_add(episode_multi_ep_sigs.get(&ep).map_or(0, Vec::len));
                }
                layer_owner_group_intern.insert(owners.clone(), id);
                layer_owner_group_budget.push(budget);
                id
            };
            layer_segment_owner_group.insert(seg_key, group_id);
        }
    }
    for (&(ep_id, epoch), &first_gen) in &episode_owned_epoch_first_gen {
        epoch_owner_first_gens
            .entry(epoch)
            .or_default()
            .push((first_gen, ep_id));
    }
    for owners in epoch_owner_first_gens.values_mut() {
        owners.sort_unstable();
    }
    let multi_epoch_memo_cap = multi_epoch_retained_indexed_cap
        .saturating_add(multi_epoch_owner_first_gen.len())
        .max(64);
    let seg_index_retained_cap = multi_epoch_memo_cap
        .max(summary_all_eps.len())
        .max(layer_segment_owner_set.len());
    SupersededCompletionSets {
        generations,
        summary_intern,
        summary_all_eps,
        summary_all_eps_sig,
        episode_multi_ep_sigs,
        seg_index_retained_cap,
        layer_segment_owners,
        layer_segment_owner_group,
        layer_owner_group_budget,
        layer_segment_owner_set,
        episode_owned_epoch_first_gen,
        epoch_earliest_owner_gen,
        epoch_owner_first_gens,
        #[cfg(test)]
        episode_summaries,
        episode_summary_ids,
        episode_sg_ids,
        sg_signatures,
        episode_sg_sig,
        generation_epoch_base,
        epoch_summary_min_gen,
        epoch_owner_group,
        epoch_owner_order,
        owner_order_groups,
        owner_order_blocks,
        epoch_min_first_gen,
        owner_groups,
        owner_group_sg_total,
        owner_group_unique_sig_sg_total,
        multi_epoch_retained_indexed_cap,
        multi_epoch_memo_cap,
        summary_groups,
        summary_to_sg,
        multi_epoch_owner_first_gen,
        multi_epoch_cache: std::cell::RefCell::new(MultiEpochCacheState::default()),
        marker_classifications,
    }
}

/// Computes both superseded restored-record generations and per-episode old
/// summaries in one `completion_episodes` pass for snapshot-scoped caching.
pub(in crate::storage) fn superseded_completion_sets(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<SupersededCompletionSets, StoreError> {
    super::super::query::on_one_snapshot(connection, |connection| {
        let resolved = completion_episodes_with_reserved(connection, id)?;
        Ok(superseded_completion_sets_from_episodes(
            &resolved.episodes,
            resolved.generation_epoch_base,
        ))
    })
}

type TaggedSupersessionKey = (
    usize,
    chrono::DateTime<chrono::Utc>,
    crate::task_sync::SharedActor,
);
type UntaggedSupersessionKey = (chrono::DateTime<chrono::Utc>, crate::task_sync::SharedActor);

#[cfg(test)]
thread_local! {
    pub(crate) static RESTORED_PROVENANCE_EVENT_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentEpisodeTag {
    Unique(usize),
    Conflicting,
}

fn merge_segment_episode_tag(slot: &mut Option<SegmentEpisodeTag>, ep: usize) {
    match *slot {
        None => *slot = Some(SegmentEpisodeTag::Unique(ep)),
        Some(SegmentEpisodeTag::Unique(prev)) if prev == ep => {}
        Some(_) => *slot = Some(SegmentEpisodeTag::Conflicting),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentCompletionIdentity {
    Unique(UntaggedSupersessionKey),
    Conflicting,
}

fn merge_segment_completion_identity(
    slot: &mut Option<SegmentCompletionIdentity>,
    key: UntaggedSupersessionKey,
) {
    match slot {
        None => {
            *slot = Some(SegmentCompletionIdentity::Unique(key));
        }
        Some(SegmentCompletionIdentity::Unique(prev_key)) => {
            if *prev_key != key {
                *slot = Some(SegmentCompletionIdentity::Conflicting);
            }
        }
        Some(SegmentCompletionIdentity::Conflicting) => {}
    }
}

/// Per-`WorkRestoredRecord` intra-record episode provenance built in one pass
/// (`O(E)` expected time and `O(E)` space using a hash index for keyed tags
/// and a segment-indexed vector for per-segment completion identities) and
/// reused in `O(1)` expected time across `history.completion`, every
/// `shared_completion_text` marker, and every `completion_checkpoint` event.
pub(in crate::storage) struct RestoredRecordProvenance {
    pub(in crate::storage) event_segments: Vec<usize>,
    by_segment_key: std::collections::HashMap<(usize, UntaggedSupersessionKey), SegmentEpisodeTag>,
    segment_identities: Vec<Option<SegmentCompletionIdentity>>,
}

impl RestoredRecordProvenance {
    pub(in crate::storage) fn build(restored: &crate::graph_snapshot::RestoredRecord) -> Self {
        let event_segments = restored_event_lifecycle_segments(&restored.history.events);
        let segment_count = event_segments.last().copied().unwrap_or(0) + 1;
        let mut by_segment_key: std::collections::HashMap<
            (usize, UntaggedSupersessionKey),
            SegmentEpisodeTag,
        > = std::collections::HashMap::new();
        let mut segment_identities: Vec<Option<SegmentCompletionIdentity>> =
            vec![None; segment_count];
        for (idx, event) in restored.history.events.iter().enumerate() {
            #[cfg(test)]
            RESTORED_PROVENANCE_EVENT_VISITS
                .with(|visits| visits.set(visits.get().saturating_add(1)));
            let seg = event_segments[idx];
            let is_completion_identity =
                event.kind == "completed" || event.kind == "shared_completion_text";
            if !is_completion_identity && event.completion_episode.is_none() {
                continue;
            }
            let untagged_key = (
                event.occurred_at,
                crate::task_sync::SharedActor::from_actor(&event.actor),
            );
            if let Some(ep) = event.completion_episode {
                if is_completion_identity {
                    by_segment_key
                        .entry((seg, untagged_key.clone()))
                        .and_modify(|existing| {
                            let mut slot = Some(*existing);
                            merge_segment_episode_tag(&mut slot, ep);
                            if let Some(updated) = slot {
                                *existing = updated;
                            }
                        })
                        .or_insert(SegmentEpisodeTag::Unique(ep));
                    merge_segment_completion_identity(&mut segment_identities[seg], untagged_key);
                } else {
                    by_segment_key
                        .entry((seg, untagged_key))
                        .and_modify(|existing| {
                            let mut slot = Some(*existing);
                            merge_segment_episode_tag(&mut slot, ep);
                            if let Some(updated) = slot {
                                *existing = updated;
                            }
                        })
                        .or_insert(SegmentEpisodeTag::Unique(ep));
                }
            } else if is_completion_identity {
                merge_segment_completion_identity(&mut segment_identities[seg], untagged_key);
            }
        }
        let last_segment = event_segments.last().copied().unwrap_or(0);
        if let Some(comp) = &restored.history.completion {
            let untagged_key = (
                comp.completed_at,
                crate::task_sync::SharedActor::from_actor(&comp.actor),
            );
            if let Some(ep) = comp.completion_episode {
                by_segment_key
                    .entry((last_segment, untagged_key.clone()))
                    .and_modify(|existing| {
                        let mut slot = Some(*existing);
                        merge_segment_episode_tag(&mut slot, ep);
                        if let Some(updated) = slot {
                            *existing = updated;
                        }
                    })
                    .or_insert(SegmentEpisodeTag::Unique(ep));
            }
            merge_segment_completion_identity(&mut segment_identities[last_segment], untagged_key);
        }
        Self {
            event_segments,
            by_segment_key,
            segment_identities,
        }
    }

    fn last_segment(&self) -> usize {
        self.event_segments.last().copied().unwrap_or(0)
    }
}

/// Supersession verdict for a completion marker, payload, or checkpoint inside
/// a `WorkRestoredRecord`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::storage) enum RestoredMarkerSupersession {
    /// Bound to an episode that superseded this summary, or unambiguous across
    /// all episodes sharing `(completed_at, actor)` (no episode still holds
    /// this summary live).
    Superseded,
    /// Bound to an episode that did not supersede this summary, or no episode
    /// sharing `(completed_at, actor)` superseded it.
    NotSuperseded,
    /// Untagged foreign marker/completion/checkpoint without verified episode
    /// provenance where multiple episodes exist, at least one superseded this
    /// summary, and at least one other still holds this summary live.
    Unresolved,
}

/// Snapshot-scoped supersession lookup for native evidence disclosure and
/// closure probing, computed in one `completion_episodes` pass per `WorkId`.
#[derive(Default)]
pub(crate) struct WorkDisclosureSupersession {
    pub native_records: BTreeMap<ObjectId, String>,
    pub restored_records: std::collections::BTreeSet<ObjectId>,
    pub sets: SupersededCompletionSets,
    tagged_superseded: BTreeMap<TaggedSupersessionKey, std::collections::BTreeSet<String>>,
    untagged_superseded: BTreeMap<UntaggedSupersessionKey, std::collections::BTreeSet<String>>,
    untagged_live: BTreeMap<UntaggedSupersessionKey, std::collections::BTreeSet<String>>,
    all_live_summaries: std::collections::BTreeSet<String>,
    episode_count_by_key: BTreeMap<UntaggedSupersessionKey, usize>,
    sole_episode_by_key: BTreeMap<UntaggedSupersessionKey, Option<usize>>,
    episode_key_by_id: BTreeMap<usize, UntaggedSupersessionKey>,
    local_restored_record_generations: BTreeMap<ObjectId, usize>,
    restored_record_episodes: BTreeMap<ObjectId, (usize, UntaggedSupersessionKey)>,
    restored_marker_episodes: BTreeMap<(ObjectId, usize), (usize, UntaggedSupersessionKey)>,
    current_completion: Option<crate::WorkGraphSnapshotCompletion>,
}

impl WorkDisclosureSupersession {
    #[cfg(test)]
    pub(in crate::storage) fn is_restored_completion_superseded(
        &self,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> bool {
        self.is_restored_completion_superseded_in_record(None, completion)
    }

    /// Classifies `restored.history.completion` in `O(1)` expected provenance
    /// lookup using precomputed `RestoredRecordProvenance`, preventing
    /// superseded completion payloads on foreign `WorkRestoredRecord`s
    /// (including eventless records and records carrying unknown/colliding peer
    /// ordinals) from passing disclosure.
    pub(in crate::storage) fn classify_restored_completion_supersession_in_restored_record(
        &self,
        record_id: &ObjectId,
        provenance: &RestoredRecordProvenance,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> RestoredMarkerSupersession {
        #[cfg(test)]
        SUPERSESSION_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
        let actor = crate::task_sync::SharedActor::from_actor(&completion.actor);
        let untagged_key = (completion.completed_at, actor);
        let is_local_record = self
            .local_restored_record_generations
            .contains_key(record_id);
        let verified_ep = self
            .restored_record_episodes
            .get(record_id)
            .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            .or_else(|| {
                is_local_record
                    .then(|| {
                        self.verify_explicit_episode_for_key(
                            completion.completion_episode,
                            &untagged_key,
                        )
                        .or_else(|| {
                            self.verified_intra_record_episode_for_key(
                                provenance,
                                provenance.last_segment(),
                                &untagged_key,
                            )
                        })
                    })
                    .flatten()
            })
            .or_else(|| {
                self.sole_episode_by_key
                    .get(&untagged_key)
                    .copied()
                    .flatten()
            });
        if let Some(ep) = verified_ep {
            return if self.is_tagged_superseded(ep, &untagged_key, &completion.summary)
                || self.is_stale_against_sole_current_completion(&untagged_key, completion)
            {
                RestoredMarkerSupersession::Superseded
            } else {
                RestoredMarkerSupersession::NotSuperseded
            };
        }
        self.classify_untagged_completion_supersession(&untagged_key, completion)
    }

    /// Classifies a `completion_checkpoint` event inside a `WorkRestoredRecord`.
    /// Generation-indexed epoch lookups are strictly gated on verified local
    /// `work_restored_records` identity; foreign peer records resolve their
    /// local episode strictly through unique `(completed_at, actor)` completion
    /// identity (`sole_episode_by_key`, never trusting host-local peer ordinals
    /// on duplicated keys), falling back to `Unresolved` when live elsewhere or
    /// `Superseded` when superseded-only.
    pub(in crate::storage) fn classify_restored_checkpoint_supersession_in_restored_record(
        &self,
        record_id: &ObjectId,
        restored: &crate::graph_snapshot::RestoredRecord,
        provenance: &RestoredRecordProvenance,
        event_idx: usize,
        event: &crate::WorkGraphSnapshotEvent,
    ) -> RestoredMarkerSupersession {
        if !event.completion_checkpoint {
            return RestoredMarkerSupersession::NotSuperseded;
        }
        let Some(reason) = event.reason.as_deref() else {
            return RestoredMarkerSupersession::NotSuperseded;
        };
        let Some(&seg) = provenance.event_segments.get(event_idx) else {
            return RestoredMarkerSupersession::NotSuperseded;
        };
        if self.local_restored_record_generations.get(record_id) == Some(&restored.generation_index)
        {
            return if is_superseded_restored_checkpoint(
                event,
                restored.generation_index,
                seg,
                &self.sets,
            ) {
                RestoredMarkerSupersession::Superseded
            } else {
                RestoredMarkerSupersession::NotSuperseded
            };
        }
        #[cfg(test)]
        SUPERSESSION_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
        let Some(&summary_id) = self.sets.summary_intern.get(reason) else {
            return RestoredMarkerSupersession::NotSuperseded;
        };
        if let Some(SegmentCompletionIdentity::Unique(key)) = provenance
            .segment_identities
            .get(seg)
            .and_then(Option::as_ref)
        {
            // Keep the segment's `(completed_at, actor)` completion key and
            // scope both superseded and live summary checks strictly to `key`
            // (never trusting peer host-local ordinals and never falling back
            // to unrelated episodes under different actor/time keys).
            if let Some(Some(sole_ep)) = self.sole_episode_by_key.get(key) {
                return if self
                    .sets
                    .episode_summary_ids
                    .get(sole_ep)
                    .is_some_and(|old_ids| old_ids.contains(&summary_id))
                {
                    RestoredMarkerSupersession::Superseded
                } else {
                    RestoredMarkerSupersession::NotSuperseded
                };
            }
            let superseded_for_key = self
                .untagged_superseded
                .get(key)
                .is_some_and(|summaries| summaries.contains(reason));
            if !superseded_for_key {
                return RestoredMarkerSupersession::NotSuperseded;
            }
            return if self
                .untagged_live
                .get(key)
                .is_some_and(|summaries| summaries.contains(reason))
            {
                RestoredMarkerSupersession::Unresolved
            } else {
                RestoredMarkerSupersession::Superseded
            };
        }
        if self.all_live_summaries.contains(reason) {
            RestoredMarkerSupersession::Unresolved
        } else {
            RestoredMarkerSupersession::Superseded
        }
    }

    /// Classifies a `shared_completion_text` marker inside a `WorkRestoredRecord`
    /// in `O(1)` expected provenance lookup using precomputed
    /// `RestoredRecordProvenance`, resolving episode provenance in strict order:
    /// 1. Local replay marker/record bindings (`restored_marker_episodes` / `restored_record_episodes`).
    /// 2. For verified local `work_restored_records` rows: explicit or segment
    ///    `completion_episode` tags verified against `episode_key_by_id`.
    /// 3. For foreign peer records: unique `(completed_at, actor)` completion
    ///    identity (`sole_episode_by_key`); duplicated keys never trust peer
    ///    host-local ordinals and fall through to step 4.
    /// 4. Untagged superseded/live fallback (`Superseded` when live nowhere,
    ///    `Unresolved` when both superseded in one episode and live in another).
    pub(in crate::storage) fn classify_restored_marker_supersession_in_restored_record(
        &self,
        record_id: &ObjectId,
        provenance: &RestoredRecordProvenance,
        event_idx: usize,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> RestoredMarkerSupersession {
        #[cfg(test)]
        SUPERSESSION_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
        let actor = crate::task_sync::SharedActor::from_actor(&completion.actor);
        let untagged_key = (completion.completed_at, actor);
        let is_local_record = self
            .local_restored_record_generations
            .contains_key(record_id);
        let verified_ep = self
            .restored_marker_episodes
            .get(&(record_id.clone(), event_idx))
            .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            .or_else(|| {
                self.restored_record_episodes
                    .get(record_id)
                    .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            })
            .or_else(|| {
                is_local_record
                    .then(|| {
                        self.verify_explicit_episode_for_key(
                            completion.completion_episode,
                            &untagged_key,
                        )
                        .or_else(|| {
                            provenance.event_segments.get(event_idx).and_then(|&seg| {
                                self.verified_intra_record_episode_for_key(
                                    provenance,
                                    seg,
                                    &untagged_key,
                                )
                            })
                        })
                    })
                    .flatten()
            })
            .or_else(|| {
                self.sole_episode_by_key
                    .get(&untagged_key)
                    .copied()
                    .flatten()
            });
        if let Some(ep) = verified_ep {
            return if self.is_tagged_superseded(ep, &untagged_key, &completion.summary)
                || self.is_stale_against_sole_current_completion(&untagged_key, completion)
            {
                RestoredMarkerSupersession::Superseded
            } else {
                RestoredMarkerSupersession::NotSuperseded
            };
        }
        self.classify_untagged_completion_supersession(&untagged_key, completion)
    }

    #[cfg(test)]
    pub(in crate::storage) fn classify_restored_marker_supersession_in_record(
        &self,
        record_id: &ObjectId,
        event_idx: usize,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> RestoredMarkerSupersession {
        #[cfg(test)]
        SUPERSESSION_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
        let actor = crate::task_sync::SharedActor::from_actor(&completion.actor);
        let untagged_key = (completion.completed_at, actor);
        let resolved_ep = self
            .verify_explicit_episode_for_key(completion.completion_episode, &untagged_key)
            .or_else(|| {
                self.restored_marker_episodes
                    .get(&(record_id.clone(), event_idx))
                    .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            })
            .or_else(|| {
                self.restored_record_episodes
                    .get(record_id)
                    .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            });
        if let Some(ep) = resolved_ep {
            return if self.is_tagged_superseded(ep, &untagged_key, &completion.summary)
                || self.is_stale_against_sole_current_completion(&untagged_key, completion)
            {
                RestoredMarkerSupersession::Superseded
            } else {
                RestoredMarkerSupersession::NotSuperseded
            };
        }
        self.classify_untagged_completion_supersession(&untagged_key, completion)
    }

    #[cfg(test)]
    pub(in crate::storage) fn is_restored_marker_superseded_in_record(
        &self,
        record_id: &ObjectId,
        event_idx: usize,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> bool {
        self.classify_restored_marker_supersession_in_record(record_id, event_idx, completion)
            == RestoredMarkerSupersession::Superseded
    }

    #[cfg(test)]
    pub(in crate::storage) fn is_restored_completion_superseded_in_record(
        &self,
        record_id: Option<&ObjectId>,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> bool {
        #[cfg(test)]
        SUPERSESSION_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
        let actor = crate::task_sync::SharedActor::from_actor(&completion.actor);
        let untagged_key = (completion.completed_at, actor);
        let resolved_ep = self
            .verify_explicit_episode_for_key(completion.completion_episode, &untagged_key)
            .or_else(|| {
                record_id
                    .and_then(|id| self.restored_record_episodes.get(id))
                    .and_then(|(ep, rec_key)| (*rec_key == untagged_key).then_some(*ep))
            });
        if let Some(ep) = resolved_ep {
            return self.is_tagged_superseded(ep, &untagged_key, &completion.summary)
                || self.is_stale_against_sole_current_completion(&untagged_key, completion);
        }
        self.classify_untagged_completion_supersession(&untagged_key, completion)
            == RestoredMarkerSupersession::Superseded
    }

    fn verify_explicit_episode_for_key(
        &self,
        ep: Option<usize>,
        untagged_key: &UntaggedSupersessionKey,
    ) -> Option<usize> {
        ep.filter(|id| self.episode_key_by_id.get(id) == Some(untagged_key))
    }

    fn is_tagged_superseded(
        &self,
        ep: usize,
        untagged_key: &UntaggedSupersessionKey,
        summary: &str,
    ) -> bool {
        self.tagged_superseded
            .get(&(ep, untagged_key.0, untagged_key.1.clone()))
            .is_some_and(|summaries| summaries.contains(summary))
    }

    fn is_stale_against_sole_current_completion(
        &self,
        untagged_key: &UntaggedSupersessionKey,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> bool {
        self.episode_count_by_key
            .get(untagged_key)
            .copied()
            .unwrap_or(0)
            <= 1
            && self.current_completion.as_ref().is_some_and(|current| {
                current.completed_at == completion.completed_at
                    && crate::task_sync::SharedActor::from_actor(&current.actor) == untagged_key.1
                    && current.summary != completion.summary
            })
    }

    fn verified_intra_record_episode_for_key(
        &self,
        provenance: &RestoredRecordProvenance,
        target_segment: usize,
        untagged_key: &UntaggedSupersessionKey,
    ) -> Option<usize> {
        let SegmentEpisodeTag::Unique(ep) = provenance
            .by_segment_key
            .get(&(target_segment, untagged_key.clone()))
            .copied()?
        else {
            return None;
        };
        (self.episode_key_by_id.get(&ep) == Some(untagged_key)).then_some(ep)
    }

    fn classify_untagged_completion_supersession(
        &self,
        untagged_key: &UntaggedSupersessionKey,
        completion: &crate::WorkGraphSnapshotCompletion,
    ) -> RestoredMarkerSupersession {
        let ep_count = self
            .episode_count_by_key
            .get(untagged_key)
            .copied()
            .unwrap_or(0);
        let superseded_any = self
            .untagged_superseded
            .get(untagged_key)
            .is_some_and(|summaries| summaries.contains(&completion.summary));
        if ep_count <= 1 {
            if superseded_any
                || self.is_stale_against_sole_current_completion(untagged_key, completion)
            {
                return RestoredMarkerSupersession::Superseded;
            }
            return RestoredMarkerSupersession::NotSuperseded;
        }
        if !superseded_any {
            return RestoredMarkerSupersession::NotSuperseded;
        }
        if self
            .untagged_live
            .get(untagged_key)
            .is_some_and(|summaries| summaries.contains(&completion.summary))
        {
            return RestoredMarkerSupersession::Unresolved;
        }
        RestoredMarkerSupersession::Superseded
    }
}

pub(in crate::storage) fn work_disclosure_supersession(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<WorkDisclosureSupersession, StoreError> {
    super::super::query::on_one_snapshot(connection, |connection| {
        let resolved = completion_episodes_with_reserved(connection, id)?;
        let episodes = resolved.episodes;
        if episodes.is_empty() {
            return Ok(WorkDisclosureSupersession::default());
        }
        let native_records = superseded_completion_record_ids_from_episodes(connection, &episodes)?;
        let restored_records = superseded_restored_record_ids_from_episodes(&episodes);
        let sets =
            superseded_completion_sets_from_episodes(&episodes, resolved.generation_epoch_base);
        let mut tagged_superseded: BTreeMap<
            TaggedSupersessionKey,
            std::collections::BTreeSet<String>,
        > = BTreeMap::new();
        let mut untagged_superseded: BTreeMap<
            UntaggedSupersessionKey,
            std::collections::BTreeSet<String>,
        > = BTreeMap::new();
        let mut untagged_live: BTreeMap<
            UntaggedSupersessionKey,
            std::collections::BTreeSet<String>,
        > = BTreeMap::new();
        let mut all_live_summaries: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut episode_count_by_key: BTreeMap<UntaggedSupersessionKey, usize> = BTreeMap::new();
        let mut sole_episode_by_key: BTreeMap<UntaggedSupersessionKey, Option<usize>> =
            BTreeMap::new();
        let mut episode_key_by_id: BTreeMap<usize, UntaggedSupersessionKey> = BTreeMap::new();
        let mut local_restored_record_generations: BTreeMap<ObjectId, usize> = BTreeMap::new();
        {
            let mut rec_stmt = connection.prepare_cached(
                "SELECT record_id, generation_index
                 FROM work_restored_records
                 WHERE work_id = ?1",
            )?;
            let mut rec_rows = rec_stmt.query([id.0.to_string()])?;
            while let Some(row) = rec_rows.next()? {
                let raw_rec_id: String = row.get(0)?;
                let gen_i64: i64 = row.get(1)?;
                let rec_id = ObjectId::from_stored(raw_rec_id.clone())
                    .ok_or(StoreError::InvalidStoredKey(raw_rec_id))?;
                let gen_idx = usize::try_from(gen_i64).map_err(|_| {
                    StoreError::InvalidWorkProjection(
                        "restored generation index out of range".into(),
                    )
                })?;
                local_restored_record_generations.insert(rec_id, gen_idx);
            }
        }
        let mut restored_record_episodes: BTreeMap<ObjectId, (usize, UntaggedSupersessionKey)> =
            BTreeMap::new();
        let mut restored_marker_episodes: BTreeMap<
            (ObjectId, usize),
            (usize, UntaggedSupersessionKey),
        > = BTreeMap::new();
        for (idx, episode) in episodes.iter().enumerate() {
            let Some(last) = episode.revisions.last() else {
                continue;
            };
            let ep_id = episode.episode_id(idx);
            let completed_at = episode.revisions[0].completed_at;
            let actor = episode.revisions[0].actor.clone();
            let untagged_key = (completed_at, actor.clone());
            *episode_count_by_key
                .entry(untagged_key.clone())
                .or_default() += 1;
            sole_episode_by_key
                .entry(untagged_key.clone())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(ep_id));
            episode_key_by_id.insert(ep_id, untagged_key.clone());
            untagged_live
                .entry(untagged_key.clone())
                .or_default()
                .insert(last.summary.clone());
            all_live_summaries.insert(last.summary.clone());
            for (record_id, _, _) in &episode.restored_layers {
                restored_record_episodes.insert(record_id.clone(), (ep_id, untagged_key.clone()));
            }
            for (record_id, _, event_idx, _) in &episode.restored_marker_events {
                restored_marker_episodes.insert(
                    (record_id.clone(), *event_idx),
                    (ep_id, untagged_key.clone()),
                );
            }
            for entry in &episode.revisions {
                if entry.summary != last.summary {
                    tagged_superseded
                        .entry((ep_id, completed_at, actor.clone()))
                        .or_default()
                        .insert(entry.summary.clone());
                    untagged_superseded
                        .entry(untagged_key.clone())
                        .or_default()
                        .insert(entry.summary.clone());
                }
            }
        }
        let current_completion = match current_original_completion(connection, id)? {
            Some((item, mut completion)) => {
                let shared =
                    retained_with_notes(connection, &item, false)?.and_then(|task| task.completion);
                let original_actor = crate::task_sync::SharedActor::from_actor(&completion.actor);
                if let Some(candidate) = shared.filter(|shared| {
                    shared.completed_at == completion.completed_at
                        && shared.actor == original_actor
                        && shared.summary != completion.summary
                }) && let Some(text) = revised_completion_text_from_episodes(
                    &episodes,
                    &completion,
                    &original_actor,
                    &candidate,
                ) {
                    completion.summary = text;
                }
                Some(completion)
            }
            None => None,
        };
        Ok(WorkDisclosureSupersession {
            native_records,
            restored_records,
            sets,
            tagged_superseded,
            untagged_superseded,
            untagged_live,
            all_live_summaries,
            episode_count_by_key,
            sole_episode_by_key,
            episode_key_by_id,
            local_restored_record_generations,
            restored_record_episodes,
            restored_marker_episodes,
            current_completion,
        })
    })
}

/// Snapshot-consistent completion text correction and supersession sets
/// derived from at most one `completion_episodes` pass.
pub(crate) struct CompletionProjectionView {
    pub correction: Result<Option<(String, String)>, StoreError>,
    pub superseded: Result<SupersededCompletionSets, StoreError>,
}

pub(in crate::storage) fn completion_projection_view(
    connection: &Connection,
    id: crate::WorkId,
    include_correction: bool,
    include_superseded: bool,
) -> Result<CompletionProjectionView, StoreError> {
    if !include_correction && !include_superseded {
        return Ok(CompletionProjectionView {
            correction: Ok(None),
            superseded: Ok(SupersededCompletionSets::default()),
        });
    }
    super::super::query::on_one_snapshot(connection, |connection| {
        let mut cached_episodes: Option<(Vec<CompletionEpisode>, BTreeMap<usize, usize>)> = None;
        let mut episodes_errored = false;
        let correction = if include_correction {
            completion_text_correction_with_cache(
                connection,
                id,
                &mut cached_episodes,
                &mut episodes_errored,
            )
        } else {
            Ok(None)
        };
        let superseded = if include_superseded {
            if let Some((episodes, generation_epoch_base)) = cached_episodes {
                Ok(superseded_completion_sets_from_episodes(
                    &episodes,
                    generation_epoch_base,
                ))
            } else if episodes_errored {
                Ok(SupersededCompletionSets::default())
            } else {
                completion_episodes_with_reserved(connection, id).map(|resolved| {
                    superseded_completion_sets_from_episodes(
                        &resolved.episodes,
                        resolved.generation_epoch_base,
                    )
                })
            }
        } else {
            Ok(SupersededCompletionSets::default())
        };
        Ok(CompletionProjectionView {
            correction,
            superseded,
        })
    })
}

/// Maps each completion episode ordinal that has superseded completion text to
/// the exact set of old summaries superseded in that episode.
#[cfg(test)]
pub(in crate::storage) fn superseded_completion_episode_summaries(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<BTreeMap<usize, std::collections::BTreeSet<String>>, StoreError> {
    Ok(superseded_completion_sets(connection, id)?.episode_summaries)
}

pub(in crate::storage) fn superseded_completion_record_ids_from_episodes(
    connection: &Connection,
    episodes: &[CompletionEpisode],
) -> Result<BTreeMap<ObjectId, String>, StoreError> {
    let mut affected = BTreeMap::new();
    for episode in episodes {
        let Some(seal_id) = &episode.seal_id else {
            continue;
        };
        let Some(last) = episode.revisions.last() else {
            continue;
        };
        if episode.revisions[0].summary == last.summary {
            continue;
        }
        let seal: crate::CompletionSeal =
            super::super::load_typed_work_object(connection, seal_id, "completion_seal")?;
        let Some(checkpoint_id) = &seal.checkpoint else {
            continue;
        };
        let checkpoint: crate::WorkCheckpoint =
            super::super::load_typed_work_object(connection, checkpoint_id, "work_checkpoint")?;
        if last.summary != checkpoint.summary {
            affected.insert(checkpoint_id.clone(), checkpoint.summary.clone());
            for evidence in checkpoint.evidence {
                affected.insert(evidence, checkpoint.summary.clone());
            }
        }
    }
    Ok(affected)
}

/// Native checkpoint and evidence identities tied to a corrected completion.
#[cfg(test)]
pub(in crate::storage) fn superseded_completion_record_ids(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<BTreeMap<ObjectId, String>, StoreError> {
    #[cfg(test)]
    SUPERSESSION_READS.with(|count| count.set(count.get() + 1));
    super::super::query::on_one_snapshot(connection, |connection| {
        let episodes = completion_episodes(connection, id)?;
        superseded_completion_record_ids_from_episodes(connection, &episodes)
    })
}

/// Native checkpoint and evidence identities tied to a corrected native
/// completion whose record ids intersect `candidate_ids`.
///
/// Short-circuits in O(1) when `candidate_ids` is empty (avoiding lifecycle
/// scans on zero-note tasks, restricted tasks, or notes-disabled
/// postconditions) and skips planning-window checks for seals whose checkpoint
/// and evidence do not intersect `candidate_ids`. Candidate ids are checked
/// against native seal checkpoints without requiring their canonical evidence
/// object to remain present in `objects`, so a missing local original cannot
/// bypass supersession suppression of a retained shared note.
pub(in crate::storage::work::task_sync) fn native_superseded_completion_record_ids_for_candidates(
    connection: &Connection,
    item: &WorkItem,
    candidate_ids: &std::collections::BTreeSet<ObjectId>,
) -> Result<BTreeMap<ObjectId, String>, StoreError> {
    if candidate_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    #[cfg(test)]
    SUPERSESSION_READS.with(|count| count.set(count.get() + 1));
    super::super::query::on_one_snapshot(connection, |connection| {
        let lifecycle_events = super::super::query::completion_lifecycle_events_for_item(
            connection,
            &item.project_id,
            item.work_id,
        )?;
        let mut reopen_positions = Vec::new();
        let mut has_native_completed = false;
        for (pos, _, event) in &lifecycle_events {
            match event.transition {
                crate::WorkTransition::Reopened { .. } => reopen_positions.push(*pos),
                crate::WorkTransition::Completed { .. } => has_native_completed = true,
                _ => {}
            }
        }
        if !has_native_completed {
            return Ok(BTreeMap::new());
        }
        let next_reopen = |start: i64| -> Option<i64> {
            let idx = reopen_positions.partition_point(|&pos| pos <= start);
            reopen_positions.get(idx).copied()
        };
        let work_id_str = item.work_id.0.to_string();
        let mut affected = BTreeMap::new();
        for (pos, _, event) in &lifecycle_events {
            let crate::WorkTransition::Completed { seal } = &event.transition else {
                continue;
            };
            let seal_obj: crate::CompletionSeal =
                super::super::load_typed_work_object(connection, seal, "completion_seal")?;
            if seal_obj.work_id != item.work_id || seal_obj.completed_at != event.created_at {
                return Err(StoreError::InvalidWorkProjection(
                    "snapshot completion event disagrees with its seal".into(),
                ));
            }
            let Some(checkpoint_id) = &seal_obj.checkpoint else {
                continue;
            };
            let checkpoint: crate::WorkCheckpoint =
                super::super::load_typed_work_object(connection, checkpoint_id, "work_checkpoint")?;
            if checkpoint.work_id != item.work_id {
                return Err(StoreError::InvalidWorkProjection(
                    "snapshot completion checkpoint crosses its work binding".into(),
                ));
            }
            if !candidate_ids.contains(checkpoint_id)
                && !checkpoint
                    .evidence
                    .iter()
                    .any(|ev| candidate_ids.contains(ev))
            {
                continue;
            }
            let end_pos = next_reopen(*pos);
            let latest_doc = latest_verified_planning_document_in_window(
                connection,
                item,
                &work_id_str,
                *pos,
                end_pos,
            )?;
            let seal_actor = crate::task_sync::SharedActor::from_actor(&event.actor);
            if let Some(comp) = latest_doc.and_then(|doc| doc.completion)
                && comp.completed_at == seal_obj.completed_at
                && comp.actor == seal_actor
                && comp.summary != checkpoint.summary
            {
                affected.insert(checkpoint_id.clone(), checkpoint.summary.clone());
                for evidence in checkpoint.evidence {
                    affected.insert(evidence, checkpoint.summary.clone());
                }
            }
        }
        Ok(affected)
    })
}

fn latest_verified_planning_document_in_window(
    connection: &Connection,
    item: &WorkItem,
    work_id_str: &str,
    start_pos: i64,
    end_pos: Option<i64>,
) -> Result<Option<TaskDocument>, StoreError> {
    let reconcile = |durable_rows: &mut dyn Iterator<
        Item = Result<(i64, String), rusqlite::Error>,
    >,
                     task_rows: &mut dyn Iterator<
        Item = Result<(i64, String), rusqlite::Error>,
    >|
     -> Result<Option<TaskDocument>, StoreError> {
        loop {
            match (durable_rows.next(), task_rows.next()) {
                (None, None) => return Ok(None),
                (Some(row), None) => {
                    let _ = row?;
                    return Err(super::invalid(
                        "shared planning affected-task projection is missing",
                    ));
                }
                (None, Some(row)) => {
                    let _ = row?;
                    return Err(super::invalid(
                        "durable planning membership table is missing an affected task position",
                    ));
                }
                (Some(durable), Some(task)) => {
                    let (d_pos, d_id) = durable?;
                    let (t_pos, t_id) = task?;
                    if d_pos > t_pos {
                        return Err(super::invalid(
                            "shared planning affected-task projection is missing",
                        ));
                    }
                    if t_pos > d_pos {
                        return Err(super::invalid(
                            "durable planning membership table is missing an affected task position",
                        ));
                    }
                    if d_id != t_id {
                        return Err(super::invalid(
                            "shared planning membership disagrees with project feed",
                        ));
                    }
                    let record_id = ObjectId::from_stored(d_id).ok_or_else(|| {
                        super::invalid("shared planning record identity is invalid")
                    })?;
                    if let Some(doc) =
                        verify_planning_member_on(connection, item, d_pos, &record_id, work_id_str)?
                    {
                        return Ok(Some(doc));
                    }
                }
            }
        }
    };
    if let Some(end) = end_pos {
        let mut durable_stmt = connection.prepare_cached(
            "SELECT position, record_id
             FROM work_task_sync_planning_members
             WHERE project_id = ?1 AND work_id = ?2
               AND position >= ?3 AND position < ?4
             ORDER BY position DESC",
        )?;
        let mut durable_rows = durable_stmt.query_map(
            rusqlite::params![item.project_id.0, work_id_str, start_pos, end],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut task_stmt = connection.prepare_cached(
            "SELECT task.position, entry.object_id
             FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
             JOIN work_feed_entries AS entry
               ON entry.feed_kind = 'project'
              AND entry.feed_id = task.project_id
              AND entry.position = task.position
             WHERE task.project_id = ?1
               AND task.work_id = ?2
               AND task.position >= ?3
               AND task.position < ?4
               AND task.is_planning = 1
               AND entry.object_kind = ?5
             ORDER BY task.position DESC",
        )?;
        let mut task_rows = task_stmt.query_map(
            rusqlite::params![
                item.project_id.0,
                work_id_str,
                start_pos,
                end,
                super::folder::IMPORT_PLANNING_KIND
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        reconcile(&mut durable_rows, &mut task_rows)
    } else {
        let mut durable_stmt = connection.prepare_cached(
            "SELECT position, record_id
             FROM work_task_sync_planning_members
             WHERE project_id = ?1 AND work_id = ?2
               AND position >= ?3
             ORDER BY position DESC",
        )?;
        let mut durable_rows = durable_stmt.query_map(
            rusqlite::params![item.project_id.0, work_id_str, start_pos],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut task_stmt = connection.prepare_cached(
            "SELECT task.position, entry.object_id
             FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
             JOIN work_feed_entries AS entry
               ON entry.feed_kind = 'project'
              AND entry.feed_id = task.project_id
              AND entry.position = task.position
             WHERE task.project_id = ?1
               AND task.work_id = ?2
               AND task.position >= ?3
               AND task.is_planning = 1
               AND entry.object_kind = ?4
             ORDER BY task.position DESC",
        )?;
        let mut task_rows = task_stmt.query_map(
            rusqlite::params![
                item.project_id.0,
                work_id_str,
                start_pos,
                super::folder::IMPORT_PLANNING_KIND
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        reconcile(&mut durable_rows, &mut task_rows)
    }
}

#[derive(Clone, Debug)]
pub(in crate::storage) struct CompletionEpisode {
    pub seal_id: Option<ObjectId>,
    pub snapshot_episode: Option<usize>,
    pub restored_layers: Vec<(ObjectId, usize, String)>,
    pub restored_marker_events: Vec<(ObjectId, usize, usize, String)>,
    /// Global lifecycle epochs owned by this episode mapped to the earliest
    /// `generation_index` establishing ownership in that epoch.
    pub restored_owned_epochs: BTreeMap<usize, usize>,
    /// Exact `(generation_index, lifecycle_segment)` locations where this
    /// episode had a replayed completion or `shared_completion_text` marker.
    pub restored_layer_segments: std::collections::BTreeSet<(usize, usize)>,
    pub start_position: i64,
    pub end_position: Option<i64>,
    pub revisions: Vec<crate::task_sync::SharedCompletion>,
    synthetic_orig_only: bool,
}

impl CompletionEpisode {
    pub(in crate::storage) fn episode_id(&self, fallback_idx: usize) -> usize {
        self.snapshot_episode.unwrap_or(fallback_idx)
    }

    fn push_revision(&mut self, completion: crate::task_sync::SharedCompletion) {
        if self.revisions.last() != Some(&completion) {
            self.revisions.push(completion);
        }
    }
}

fn allocate_lowest_unused_ordinal(
    used_ordinals: &mut std::collections::BTreeSet<usize>,
    max_episode_id: &mut Option<usize>,
    next_free_cursor: &mut usize,
    work_units: &mut usize,
) -> Result<usize, StoreError> {
    while *next_free_cursor <= crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL
        && used_ordinals.contains(next_free_cursor)
    {
        *next_free_cursor += 1;
        *work_units = work_units.saturating_add(1);
    }
    if *next_free_cursor > crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL {
        return Err(StoreError::InvalidWorkProjection(
            "completion episode ordinal overflow".into(),
        ));
    }
    let chosen = *next_free_cursor;
    *next_free_cursor += 1;
    used_ordinals.insert(chosen);
    *max_episode_id = Some(max_episode_id.map_or(chosen, |m| m.max(chosen)));
    Ok(chosen)
}

fn allocate_unused_ordinal(
    used_ordinals: &mut std::collections::BTreeSet<usize>,
    max_episode_id: &mut Option<usize>,
    min_len: usize,
    next_free_cursor: &mut usize,
    work_units: &mut usize,
) -> Result<usize, StoreError> {
    let candidate = max_episode_id
        .and_then(|m| m.checked_add(1))
        .map_or(min_len, |n| n.max(min_len));
    let next = if candidate <= crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL
        && !used_ordinals.contains(&candidate)
    {
        candidate
    } else {
        while *next_free_cursor <= crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL
            && used_ordinals.contains(next_free_cursor)
        {
            *next_free_cursor += 1;
            *work_units = work_units.saturating_add(1);
        }
        if *next_free_cursor > crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL {
            return Err(StoreError::InvalidWorkProjection(
                "completion episode ordinal overflow".into(),
            ));
        }
        let chosen = *next_free_cursor;
        *next_free_cursor += 1;
        chosen
    };
    used_ordinals.insert(next);
    *max_episode_id = Some(max_episode_id.map_or(next, |m| m.max(next)));
    Ok(next)
}

/// Longest suffix of `existing` that equals a prefix of `incoming`, in O(k)
/// worst-case time where `k = existing.len().min(incoming.len())`, adding every
/// comparison step to `work_units`.
fn longest_suffix_prefix_overlap(
    existing: &[crate::task_sync::SharedCompletion],
    incoming: &[crate::task_sync::SharedCompletion],
    work_units: &mut usize,
) -> usize {
    let k = existing.len().min(incoming.len());
    if k == 0 {
        return 0;
    }
    let pattern = &incoming[..k];
    let text = &existing[existing.len() - k..];
    let mut pi = vec![0usize; k];
    let mut matched = 0usize;
    for i in 1..k {
        *work_units = work_units.saturating_add(1);
        while matched > 0 && pattern[matched] != pattern[i] {
            matched = pi[matched - 1];
            *work_units = work_units.saturating_add(1);
        }
        if pattern[matched] == pattern[i] {
            matched += 1;
        }
        pi[i] = matched;
    }
    let mut state = 0usize;
    for item in text {
        *work_units = work_units.saturating_add(1);
        while state > 0 && pattern[state] != *item {
            state = pi[state - 1];
            *work_units = work_units.saturating_add(1);
        }
        if pattern[state] == *item {
            state += 1;
        }
    }
    state
}

/// Allocates a collision-free completion episode ordinal for a newly reported
/// completion whenever prior episodes or explicit episode tags exist on this item.
/// Uses authoritative durable `work_completion_episode_bounds` cross-checked
/// against rebuildable `work_restored_records` and `work_native_completion_counts`
/// in O(1), falling back to canonical replay only when an earlier snapshot
/// saturated `MAX_COMPLETION_EPISODE_ORDINAL` (`i32::MAX`).
pub(super) fn next_reported_completion_episode_id(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Option<usize>, StoreError> {
    let durable = super::super::query::durable_episode_bounds(connection, id)?;
    let rebuildable_head = super::super::query::latest_restored_projection_head(connection, id)?;
    let native_completed_raw: i64 = connection
        .prepare_cached(
            "SELECT native_completed
             FROM work_native_completion_counts
             WHERE work_id = ?1",
        )?
        .query_row([id.0.to_string()], |row| row.get(0))
        .optional()?
        .unwrap_or(0);
    let (durable_restored, durable_head, durable_native_raw) = match durable.as_ref() {
        Some(bounds) => (
            bounds.restored,
            bounds.latest_restored_head(),
            bounds.native_completed,
        ),
        None => (None, None, 0),
    };
    let rebuildable_restored = rebuildable_head.as_ref().map(|head| head.stats);
    let rebuildable_head_pair = rebuildable_head
        .as_ref()
        .map(|head| (head.generation_index, &head.record_id));
    let max_ordinal = crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL;
    let native_completed = usize::try_from(native_completed_raw)
        .map_err(|_| super::invalid("native completion count exceeds supported range"))?;
    if native_completed > max_ordinal {
        return Err(super::invalid(
            "native completion count exceeds supported range",
        ));
    }
    if durable_restored != rebuildable_restored
        || durable_head != rebuildable_head_pair
        || durable_native_raw != native_completed_raw
    {
        return Err(super::invalid(
            "completion episode bound projection disagrees with durable allocation state",
        ));
    }
    let durable_native = usize::try_from(durable_native_raw)
        .map_err(|_| super::invalid("native completion count exceeds supported range"))?;
    if durable_native > max_ordinal {
        return Err(super::invalid(
            "native completion count exceeds supported range",
        ));
    }
    let latest_bound = match durable_restored {
        None => super::super::query::RestoredNextFreeEpisode::NoRecords,
        Some(stats) => match stats.bound() {
            None => super::super::query::RestoredNextFreeEpisode::Saturated,
            Some(bound) => super::super::query::RestoredNextFreeEpisode::Next(bound),
        },
    };
    match latest_bound {
        super::super::query::RestoredNextFreeEpisode::NoRecords => {
            if durable_native == 0 {
                return Ok(None);
            }
            return Ok(Some(durable_native));
        }
        super::super::query::RestoredNextFreeEpisode::Next(0) if durable_native == 0 => {
            return Ok(None);
        }
        super::super::query::RestoredNextFreeEpisode::Next(bound) => {
            if let Ok(bound_usize) = usize::try_from(bound)
                && let Some(candidate) = bound_usize.checked_add(durable_native)
                && candidate <= max_ordinal
            {
                return Ok(Some(candidate));
            }
        }
        super::super::query::RestoredNextFreeEpisode::Saturated => {}
    }
    // Saturated/missing bound fallback: verify native completion count from
    // canonical objects, then derive exact occupancy via canonical replay
    // (`completion_episodes`) without expanding any ordinal range into memory.
    let canonical_native_raw: i64 = connection
        .prepare_cached(
            "SELECT COUNT(*)
             FROM objects AS object INDEXED BY objects_work_event_completion_lifecycle
             WHERE object.object_kind = 'work_event'
               AND json_extract(object.canonical_json, '$.work_id') = ?1
               AND json_extract(object.canonical_json, '$.transition.kind')
                   IN ('completed', 'completion_reported', 'reopened')
               AND json_extract(object.canonical_json, '$.transition.kind') = 'completed'
               AND NOT EXISTS(
                   SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
                   WHERE foreign_record.object_id = object.object_id
               )",
        )?
        .query_row([id.0.to_string()], |row| row.get(0))?;
    if canonical_native_raw != native_completed_raw {
        return Err(super::invalid(
            "native completion count projection disagrees with canonical events",
        ));
    }
    let resolved = completion_episodes_with_reserved(connection, id)?;
    let existing = resolved.episodes;
    let mut used = resolved.used_ordinals;
    let mut max_id = used.iter().next_back().copied();
    let mut cursor = 0usize;
    let mut work = 0usize;
    let next = allocate_unused_ordinal(
        &mut used,
        &mut max_id,
        existing.len(),
        &mut cursor,
        &mut work,
    )?;
    Ok(Some(next))
}

/// Validates completion episode ordinals across one work item's materialized
/// restored layers (ordered by `generation_index`) before preview or commit,
/// returning the deterministic structural work count visited.
pub(in crate::storage) fn validate_restored_completion_episodes(
    records: &[(&ObjectId, &crate::RestoredRecord)],
) -> Result<usize, StoreError> {
    let empty_reports = BTreeMap::new();
    let replay = append_restored_episodes(records, &empty_reports, |_| None, None)?;
    Ok(replay.work_units)
}

struct RestoredEpisodeReplay {
    episodes: Vec<CompletionEpisode>,
    max_episode_id: Option<usize>,
    generation_epoch_base: BTreeMap<usize, usize>,
    work_units: usize,
}

fn record_owned_epoch(
    owned: &mut BTreeMap<usize, usize>,
    epoch: usize,
    generation_index: usize,
    work_units: &mut usize,
) {
    *work_units = work_units.saturating_add(1);
    owned
        .entry(epoch)
        .and_modify(|min_gen| *min_gen = (*min_gen).min(generation_index))
        .or_insert(generation_index);
}

fn append_restored_episodes(
    records: &[(&ObjectId, &crate::RestoredRecord)],
    report_positions: &BTreeMap<ObjectId, (i64, Option<i64>)>,
    next_reopen: impl Fn(i64) -> Option<i64>,
    local_context: Option<(&Connection, &WorkItem)>,
) -> Result<RestoredEpisodeReplay, StoreError> {
    type EpisodeKey = (chrono::DateTime<chrono::Utc>, crate::task_sync::SharedActor);
    type MarkerGroup = (
        usize,
        usize,
        Option<usize>,
        Vec<(usize, crate::task_sync::SharedCompletion)>,
    );
    let mut max_episode_id: Option<usize> = None;
    let mut used_ordinals = std::collections::BTreeSet::<usize>::new();
    let mut next_free_cursor: usize = 0;
    let mut work_units: usize = 0;

    let mut prev_had_completion = false;
    for (_, record) in records {
        work_units = work_units.saturating_add(1);
        let mut has_proof = false;
        let mut has_reopen = false;
        let mut has_native_completed = false;
        let mut last_comp_kind: Option<&str> = None;
        for event in &record.history.events {
            work_units = work_units.saturating_add(1);
            match event.kind.as_str() {
                "shared_completion_proof" => has_proof = true,
                "reopened" => has_reopen = true,
                "completed" => {
                    has_native_completed = true;
                    last_comp_kind = Some("completed");
                }
                "completion_reported" => {
                    last_comp_kind = Some("completion_reported");
                }
                _ => {}
            }
            if let Some(ep) = event.completion_episode {
                if ep > crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion episode ordinal exceeds supported range".into(),
                    ));
                }
                max_episode_id = Some(max_episode_id.map_or(ep, |m| m.max(ep)));
                if event.kind != "shared_completion_text" {
                    used_ordinals.insert(ep);
                }
            }
        }
        let is_rev = has_proof
            || record
                .history
                .completion
                .as_ref()
                .is_some_and(|c| c.shared_text_revision);
        let is_carried_wrapper = !is_rev
            && prev_had_completion
            && (last_comp_kind == Some("completion_reported")
                || (last_comp_kind.is_none() && !has_reopen && !has_native_completed));

        if let Some(ep) = record
            .history
            .completion
            .as_ref()
            .and_then(|c| c.completion_episode)
        {
            if ep > crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL {
                return Err(StoreError::InvalidWorkProjection(
                    "completion episode ordinal exceeds supported range".into(),
                ));
            }
            max_episode_id = Some(max_episode_id.map_or(ep, |m| m.max(ep)));
            if !is_rev && !is_carried_wrapper {
                used_ordinals.insert(ep);
            }
        }
        if record.history.completion.is_some() {
            prev_had_completion = true;
        } else if has_reopen {
            prev_had_completion = false;
        }
    }

    let mut episodes: Vec<CompletionEpisode> = Vec::new();
    let mut tag_to_ep: BTreeMap<usize, usize> = BTreeMap::new();
    let mut explicitly_tagged_episodes: std::collections::BTreeSet<usize> =
        std::collections::BTreeSet::new();
    let mut layer_to_ep: BTreeMap<ObjectId, usize> = BTreeMap::new();
    let mut active_untagged_by_key: BTreeMap<EpisodeKey, usize> = BTreeMap::new();
    let mut untagged_by_key: BTreeMap<EpisodeKey, std::collections::BTreeSet<usize>> =
        BTreeMap::new();
    let mut generation_epoch_base: BTreeMap<usize, usize> = BTreeMap::new();
    let mut current_epoch: usize = 0;
    let mut last_completion_layer_ep: Option<usize> = None;

    let local_inherited_count = match local_context {
        Some((connection, item)) => {
            super::super::query::durable_episode_bounds(connection, item.work_id)?
                .filter(|bounds| bounds.has_restored)
                .map(|bounds| bounds.inherited_restored_count)
        }
        None => None,
    };

    for (record_id, record) in records {
        work_units = work_units.saturating_add(1);
        let episodes_before_layer = episodes.len();
        let prev_completion_layer_ep = last_completion_layer_ep;
        let prev_completion_layer_last =
            prev_completion_layer_ep.and_then(|idx| episodes[idx].revisions.last().cloned());
        let mut proof_events = record
            .history
            .events
            .iter()
            .filter(|event| event.kind == "shared_completion_proof");
        let first_proof = proof_events.next();
        if proof_events.next().is_some() {
            return Err(StoreError::InvalidWorkProjection(
                "multiple shared completion predecessor proofs in one layer".into(),
            ));
        }
        let proof_previous = match first_proof {
            Some(event) => {
                let Some((previous, _)) = event
                    .reason
                    .as_deref()
                    .and_then(crate::graph_snapshot::shared_completion_proof_links)
                else {
                    return Err(StoreError::InvalidWorkProjection(
                        "malformed shared completion predecessor proof".into(),
                    ));
                };
                if record.history.completion.is_none() {
                    return Err(StoreError::InvalidWorkProjection(
                        "shared completion predecessor proof requires a completion".into(),
                    ));
                }
                if let Some((connection, item)) = local_context
                    && let Some(proof_planning) =
                        super::reported::linked_correction_proof_planning_id(connection, record)?
                {
                    verify_proof_planning_member_by_id(connection, item, 0, &proof_planning)?;
                }
                Some(previous)
            }
            None => None,
        };
        let is_revision_layer = proof_previous.is_some()
            || record
                .history
                .completion
                .as_ref()
                .is_some_and(|completion| completion.shared_text_revision);
        if is_revision_layer
            && proof_previous.is_none()
            && local_inherited_count.is_some_and(|inherited| {
                i64::try_from(record.generation_index).is_ok_and(|gen_idx| gen_idx >= inherited)
            })
        {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion revision is missing its predecessor proof"
                    .into(),
            ));
        }
        if is_revision_layer && let Some(completion) = &record.history.completion {
            let shared = crate::task_sync::SharedCompletion {
                summary: completion.summary.clone(),
                completed_at: completion.completed_at,
                actor: crate::task_sync::SharedActor::from_actor(&completion.actor),
            };
            let ep_key = (shared.completed_at, shared.actor.clone());
            let target_idx = if let Some(prev) = &proof_previous {
                let Some(&p) = layer_to_ep.get(prev) else {
                    return Err(StoreError::InvalidWorkProjection(
                        "unresolved shared completion predecessor proof".into(),
                    ));
                };
                if let Some(tag) = completion.completion_episode
                    && (tag_to_ep.get(&tag).is_some_and(|&t| t != p)
                        || episodes[p].episode_id(p) != tag)
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
                Some(p)
            } else if let Some(tag) = completion.completion_episode {
                tag_to_ep.get(&tag).copied()
            } else {
                untagged_by_key
                    .get(&ep_key)
                    .and_then(|indices| indices.iter().next_back().copied())
            };
            if let Some(idx) = target_idx {
                let ep = &mut episodes[idx];
                if ep.revisions[0].completed_at != shared.completed_at
                    || ep.revisions[0].actor != shared.actor
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
                let has_non_proof_event = record
                    .history
                    .events
                    .iter()
                    .any(|event| event.kind != "shared_completion_proof");
                if has_non_proof_event
                    || !record.history.notes.is_empty()
                    || !record.history.source_notices.is_empty()
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "shared completion revision layer must not contain lifecycle events or notes"
                            .into(),
                    ));
                }
                if prev_completion_layer_ep != Some(idx) {
                    return Err(StoreError::InvalidWorkProjection(
                        "shared completion revision must target the current completion episode"
                            .into(),
                    ));
                }
                if let Some(tag) = completion.completion_episode {
                    if ep.snapshot_episode.is_none() {
                        ep.snapshot_episode = Some(tag);
                        used_ordinals.insert(tag);
                        tag_to_ep.insert(tag, idx);
                    }
                    explicitly_tagged_episodes.insert(idx);
                    if active_untagged_by_key.get(&ep_key) == Some(&idx) {
                        active_untagged_by_key.remove(&ep_key);
                    }
                    if let Some(set) = untagged_by_key.get_mut(&ep_key) {
                        set.remove(&idx);
                    }
                }
                // Shared-completion revision layers only carry proof events (non-proof
                // events were already refused above), so they do not advance the
                // restored lifecycle epoch.
                work_units = work_units.saturating_add(1);
                generation_epoch_base.insert(record.generation_index, current_epoch);
                ep.synthetic_orig_only = false;
                ep.restored_layers.push((
                    (*record_id).clone(),
                    record.generation_index,
                    completion.summary.clone(),
                ));
                layer_to_ep.insert((*record_id).clone(), idx);
                ep.push_revision(shared);
                last_completion_layer_ep = Some(idx);
                continue;
            }
            return Err(StoreError::InvalidWorkProjection(
                "unresolved shared completion revision target".into(),
            ));
        }

        // Record this generation's starting global lifecycle epoch in O(1);
        // segment `s` within this generation maps to global epoch `epoch_base + s`,
        // so ownership is shared across unreopened generations without O(L*E) copying.
        let epoch_base = current_epoch;
        work_units = work_units.saturating_add(1);
        generation_epoch_base.insert(record.generation_index, epoch_base);

        // Inherited shared_completion_text markers inside a native-saved layer.
        // Group in a single O(M log M) pass preserving first-seen order.
        let event_segments = restored_event_lifecycle_segments(&record.history.events);
        let lifecycle_segment = event_segments.last().copied().unwrap_or(0);
        let mut record_has_reopen = false;
        let mut has_native_completed = false;
        let mut reopened_before_any_completion = false;
        let mut saw_pre_reopen_retirement = false;
        let mut record_reopened_after_last_completion = false;
        let mut last_completion_event: Option<&str> = None;
        let mut last_completion_segment: Option<usize> = None;
        let mut group_order: Vec<MarkerGroup> = Vec::new();
        let mut group_index: BTreeMap<
            (
                usize,
                Option<usize>,
                chrono::DateTime<chrono::Utc>,
                crate::task_sync::SharedActor,
            ),
            usize,
        > = BTreeMap::new();
        let mut checkpoint_summary_by_ep: BTreeMap<usize, String> = BTreeMap::new();
        let mut tagged_native_completions: Vec<(
            usize,
            usize,
            chrono::DateTime<chrono::Utc>,
            crate::task_sync::SharedActor,
            usize,
        )> = Vec::new();
        let mut last_native_completed: Option<(
            usize,
            Option<usize>,
            chrono::DateTime<chrono::Utc>,
            crate::task_sync::SharedActor,
        )> = None;
        for (ev_idx, event) in record.history.events.iter().enumerate() {
            work_units = work_units.saturating_add(1);
            let ev_segment = event_segments[ev_idx];
            if event.completion_checkpoint
                && let (Some(ep_tag), Some(summary)) = (event.completion_episode, &event.reason)
            {
                checkpoint_summary_by_ep
                    .entry(ep_tag)
                    .or_insert_with(|| summary.clone());
            }
            match event.kind.as_str() {
                "superseded_by_import" | "disposed" => {
                    if last_completion_event.is_none() {
                        saw_pre_reopen_retirement = true;
                    }
                }
                "reopened" => {
                    record_has_reopen = true;
                    if last_completion_event.is_none() {
                        if saw_pre_reopen_retirement {
                            saw_pre_reopen_retirement = false;
                        } else {
                            reopened_before_any_completion = true;
                        }
                    } else {
                        record_reopened_after_last_completion = true;
                    }
                }
                "completed" => {
                    has_native_completed = true;
                    record_reopened_after_last_completion = false;
                    last_completion_event = Some("completed");
                    last_completion_segment = Some(ev_segment);
                    let event_actor = crate::task_sync::SharedActor::from_actor(&event.actor);
                    last_native_completed = Some((
                        ev_idx,
                        event.completion_episode,
                        event.occurred_at,
                        event_actor.clone(),
                    ));
                    if let Some(ep_tag) = event.completion_episode {
                        tagged_native_completions.push((
                            ev_idx,
                            ep_tag,
                            event.occurred_at,
                            event_actor,
                            ev_segment,
                        ));
                    }
                }
                "completion_reported" => {
                    record_reopened_after_last_completion = false;
                    last_completion_event = Some("completion_reported");
                    last_completion_segment = Some(ev_segment);
                }
                "shared_completion_text" => {
                    if let Some(summary) = &event.reason {
                        let entry = crate::task_sync::SharedCompletion {
                            summary: summary.clone(),
                            completed_at: event.occurred_at,
                            actor: crate::task_sync::SharedActor::from_actor(&event.actor),
                        };
                        let group_segment = if event.completion_episode.is_some() {
                            0
                        } else {
                            ev_segment
                        };
                        let key = (
                            group_segment,
                            event.completion_episode,
                            entry.completed_at,
                            entry.actor.clone(),
                        );
                        if let Some(&pos) = group_index.get(&key) {
                            group_order[pos].1 = group_order[pos].1.max(ev_segment);
                            group_order[pos].3.push((ev_idx, entry));
                        } else {
                            let pos = group_order.len();
                            group_index.insert(key, pos);
                            group_order.push((
                                group_segment,
                                ev_segment,
                                event.completion_episode,
                                vec![(ev_idx, entry)],
                            ));
                        }
                    }
                }
                _ => {}
            }
        }

        let mut layer_marker_by_tag: BTreeMap<usize, usize> = BTreeMap::new();
        let mut layer_marker_untagged: BTreeMap<EpisodeKey, usize> = BTreeMap::new();
        let mut layer_marker_untagged_by_last: BTreeMap<(EpisodeKey, String), usize> =
            BTreeMap::new();
        let mut final_segment_untagged: Vec<usize> = Vec::new();
        let has_shared_text_markers = !group_order.is_empty();
        for (group_segment, max_segment, first_tag, indexed_same) in group_order {
            let Some((_, first)) = indexed_same.first().cloned() else {
                continue;
            };
            let ev_markers: Vec<(usize, String)> = indexed_same
                .iter()
                .map(|(ev_idx, entry)| (*ev_idx, entry.summary.clone()))
                .collect();
            let same: Vec<crate::task_sync::SharedCompletion> =
                indexed_same.into_iter().map(|(_, entry)| entry).collect();
            work_units = work_units.saturating_add(same.len());
            let ep_key = (first.completed_at, first.actor.clone());
            let mut matched_overlap: Option<usize> = None;
            let mut existing_idx = if let Some(tag) = first_tag {
                tag_to_ep.get(&tag).copied()
            } else if group_segment > 0 {
                // A `reopened` event preceded this untagged marker group in the
                // current layer, so it starts a new completion episode rather than
                // merging into an earlier episode with the same actor/timestamp/text.
                None
            } else if let Some(idx) = active_untagged_by_key.get(&ep_key).copied() {
                // Keep one active untagged slot per `(completed_at, actor)` within the
                // current unreopened lifecycle epoch (explicitly tagged episodes stay out
                // of this index, and after a native post-import reopen `end_position` is
                // `Some`, so only overlapping markers continue the active slot). A single
                // linear KMP check decides suffix-prefix continuity in O(min(|revs|, |same|)).
                let overlap =
                    longest_suffix_prefix_overlap(&episodes[idx].revisions, &same, &mut work_units);
                if overlap > 0 {
                    matched_overlap = Some(overlap);
                    Some(idx)
                } else if !record_has_reopen && episodes[idx].end_position.is_none() {
                    matched_overlap = Some(0);
                    Some(idx)
                } else {
                    None
                }
            } else {
                None
            };
            if let (Some(tag), Some(idx)) = (first_tag, existing_idx)
                && (episodes[idx].revisions[0].completed_at != first.completed_at
                    || episodes[idx].revisions[0].actor != first.actor)
            {
                if explicitly_tagged_episodes.contains(&idx) {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
                // `episodes[idx]` only held `tag` by implicit positional
                // assignment; relocate it to the lowest unused ordinal so this
                // authored explicit tag identifies its own distinct episode.
                used_ordinals.insert(tag);
                let new_ord = allocate_lowest_unused_ordinal(
                    &mut used_ordinals,
                    &mut max_episode_id,
                    &mut next_free_cursor,
                    &mut work_units,
                )?;
                episodes[idx].snapshot_episode = Some(new_ord);
                tag_to_ep.remove(&tag);
                tag_to_ep.insert(new_ord, idx);
                if layer_marker_by_tag.get(&tag) == Some(&idx) {
                    layer_marker_by_tag.remove(&tag);
                    layer_marker_by_tag.insert(new_ord, idx);
                }
                existing_idx = None;
            }
            if let Some(idx) = existing_idx {
                let ep = &mut episodes[idx];
                if let Some(tag) = first_tag {
                    if ep.snapshot_episode.is_none() {
                        ep.snapshot_episode = Some(tag);
                        used_ordinals.insert(tag);
                        tag_to_ep.insert(tag, idx);
                    }
                    explicitly_tagged_episodes.insert(idx);
                    if active_untagged_by_key.get(&ep_key) == Some(&idx) {
                        active_untagged_by_key.remove(&ep_key);
                    }
                    if let Some(set) = untagged_by_key.get_mut(&ep_key) {
                        set.remove(&idx);
                    }
                } else {
                    record_owned_epoch(
                        &mut ep.restored_owned_epochs,
                        epoch_base.saturating_add(group_segment),
                        record.generation_index,
                        &mut work_units,
                    );
                }
                for (ev_idx, summary) in ev_markers {
                    ep.restored_layer_segments
                        .insert((record.generation_index, event_segments[ev_idx]));
                    ep.restored_marker_events.push((
                        (*record_id).clone(),
                        record.generation_index,
                        ev_idx,
                        summary,
                    ));
                }
                let overlap = matched_overlap.unwrap_or_else(|| {
                    longest_suffix_prefix_overlap(&ep.revisions, &same, &mut work_units)
                });
                for marker in same.into_iter().skip(overlap) {
                    ep.push_revision(marker);
                }
                let ep_id = ep.episode_id(idx);
                let in_final_segment = max_segment == lifecycle_segment;
                let is_untagged_ep = !explicitly_tagged_episodes.contains(&idx);
                if in_final_segment && is_untagged_ep && idx >= episodes_before_layer {
                    final_segment_untagged.push(idx);
                }
                if in_final_segment
                    && (idx >= episodes_before_layer || !record_has_reopen)
                    && let Some(last) = ep.revisions.last()
                    && is_untagged_ep
                {
                    layer_marker_untagged_by_last
                        .insert((ep_key.clone(), last.summary.clone()), idx);
                }
                layer_marker_by_tag.insert(ep_id, idx);
                if in_final_segment
                    && (idx >= episodes_before_layer || !record_has_reopen)
                    && is_untagged_ep
                {
                    layer_marker_untagged.insert(ep_key, idx);
                }
            } else {
                let idx = episodes.len();
                let snapshot_episode = match first_tag {
                    Some(tag) => {
                        used_ordinals.insert(tag);
                        max_episode_id = Some(max_episode_id.map_or(tag, |m| m.max(tag)));
                        explicitly_tagged_episodes.insert(idx);
                        Some(tag)
                    }
                    None => {
                        if used_ordinals.contains(&idx) {
                            Some(allocate_lowest_unused_ordinal(
                                &mut used_ordinals,
                                &mut max_episode_id,
                                &mut next_free_cursor,
                                &mut work_units,
                            )?)
                        } else {
                            used_ordinals.insert(idx);
                            None
                        }
                    }
                };
                let is_untagged = first_tag.is_none();
                let owned_epoch = if is_untagged {
                    Some(epoch_base.saturating_add(group_segment))
                } else if !record_has_reopen {
                    Some(epoch_base)
                } else {
                    None
                };
                let mut restored_owned_epochs = BTreeMap::new();
                if let Some(ep_epoch) = owned_epoch {
                    record_owned_epoch(
                        &mut restored_owned_epochs,
                        ep_epoch,
                        record.generation_index,
                        &mut work_units,
                    );
                }
                let restored_layer_segments = ev_markers
                    .iter()
                    .map(|&(ev_idx, _)| (record.generation_index, event_segments[ev_idx]))
                    .collect();
                let mut ep = CompletionEpisode {
                    seal_id: None,
                    snapshot_episode,
                    restored_layers: Vec::new(),
                    restored_marker_events: ev_markers
                        .into_iter()
                        .map(|(ev_idx, summary)| {
                            (
                                (*record_id).clone(),
                                record.generation_index,
                                ev_idx,
                                summary,
                            )
                        })
                        .collect(),
                    restored_owned_epochs,
                    restored_layer_segments,
                    start_position: 0,
                    end_position: next_reopen(0),
                    revisions: Vec::new(),
                    synthetic_orig_only: false,
                };
                for marker in same {
                    ep.push_revision(marker);
                }
                if let Some(last) = ep.revisions.last() {
                    let ep_id = ep.episode_id(idx);
                    let last_summary = last.summary.clone();
                    episodes.push(ep);
                    tag_to_ep.insert(ep_id, idx);
                    let in_final_segment = max_segment == lifecycle_segment;
                    layer_marker_by_tag.insert(ep_id, idx);
                    if is_untagged {
                        if !record_has_reopen {
                            active_untagged_by_key.insert(ep_key.clone(), idx);
                        } else if in_final_segment {
                            final_segment_untagged.push(idx);
                        }
                        untagged_by_key
                            .entry(ep_key.clone())
                            .or_default()
                            .insert(idx);
                        if in_final_segment {
                            layer_marker_untagged.insert(ep_key.clone(), idx);
                            layer_marker_untagged_by_last.insert((ep_key, last_summary), idx);
                        }
                    }
                }
            }
        }
        if record_has_reopen {
            active_untagged_by_key.clear();
            for idx in final_segment_untagged {
                if explicitly_tagged_episodes.contains(&idx) {
                    continue;
                }
                if let Some(first) = episodes[idx].revisions.first() {
                    active_untagged_by_key.insert((first.completed_at, first.actor.clone()), idx);
                }
            }
        }

        // Reconstruct any uncorrected historical native completions carried by
        // tagged `completed` events in this layer (and reject duplicate or
        // reused episode ordinals). Only the FINAL applicable native completed
        // event may pair with `record.history.completion`.
        let current_comp_tag = record
            .history
            .completion
            .as_ref()
            .and_then(|c| c.completion_episode);
        let final_native_is_current = last_completion_event == Some("completed")
            && !record_reopened_after_last_completion
            && record.history.completion.is_some();
        let final_native_ev_idx = last_native_completed.as_ref().map(|(idx, _, _, _)| *idx);
        let mut seen_completed_tags = std::collections::BTreeSet::new();
        for (ev_idx, ep_tag, completed_at, actor, comp_segment) in tagged_native_completions {
            work_units = work_units.saturating_add(1);
            if !seen_completed_tags.insert(ep_tag) {
                return Err(StoreError::InvalidWorkProjection(
                    "conflicting completion episode ordinal reuse".into(),
                ));
            }
            if final_native_is_current
                && final_native_ev_idx == Some(ev_idx)
                && current_comp_tag == Some(ep_tag)
            {
                continue;
            }
            if let Some(&existing) = tag_to_ep.get(&ep_tag) {
                if existing >= episodes_before_layer
                    && layer_marker_by_tag.get(&ep_tag) == Some(&existing)
                    && episodes[existing].revisions[0].completed_at == completed_at
                    && episodes[existing].revisions[0].actor == actor
                {
                    episodes[existing]
                        .restored_layer_segments
                        .insert((record.generation_index, comp_segment));
                    record_owned_epoch(
                        &mut episodes[existing].restored_owned_epochs,
                        epoch_base.saturating_add(comp_segment),
                        record.generation_index,
                        &mut work_units,
                    );
                    continue;
                }
                return Err(StoreError::InvalidWorkProjection(
                    "conflicting completion episode ordinal reuse".into(),
                ));
            }
            let summary = checkpoint_summary_by_ep
                .get(&ep_tag)
                .cloned()
                .unwrap_or_else(|| "completed".into());
            let shared = crate::task_sync::SharedCompletion {
                summary,
                completed_at,
                actor,
            };
            let idx = episodes.len();
            used_ordinals.insert(ep_tag);
            max_episode_id = Some(max_episode_id.map_or(ep_tag, |m| m.max(ep_tag)));
            let mut restored_owned_epochs = BTreeMap::new();
            record_owned_epoch(
                &mut restored_owned_epochs,
                epoch_base.saturating_add(comp_segment),
                record.generation_index,
                &mut work_units,
            );
            let ep = CompletionEpisode {
                seal_id: None,
                snapshot_episode: Some(ep_tag),
                restored_layers: Vec::new(),
                restored_marker_events: Vec::new(),
                restored_owned_epochs,
                restored_layer_segments: std::collections::BTreeSet::from([(
                    record.generation_index,
                    comp_segment,
                )]),
                start_position: 0,
                end_position: next_reopen(0),
                revisions: vec![shared],
                synthetic_orig_only: false,
            };
            episodes.push(ep);
            tag_to_ep.insert(ep_tag, idx);
            explicitly_tagged_episodes.insert(idx);
        }

        if let Some(completion) = &record.history.completion {
            let shared = crate::task_sync::SharedCompletion {
                summary: completion.summary.clone(),
                completed_at: completion.completed_at,
                actor: crate::task_sync::SharedActor::from_actor(&completion.actor),
            };
            if final_native_is_current
                && let Some((_, last_tag, last_at, last_actor)) = &last_native_completed
            {
                // Always bind actor and explicit episode ordinal to the final native
                // `completed` event; also enforce timestamp agreement whenever reopens
                // or shared-completion text markers are present, while preserving
                // presentation-only carried timestamps on single-episode histories.
                let require_timestamp_match = record_has_reopen || has_shared_text_markers;
                if shared.actor != *last_actor
                    || (require_timestamp_match && completion.completed_at != *last_at)
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "completion proof disagrees with final native completed event".into(),
                    ));
                }
                if completion.completion_episode != *last_tag {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
            }
            let ep_key = (shared.completed_at, shared.actor.clone());
            // A native-saved wrapper layer after a restored or reported completion
            // echoes the preceding completion layer's episode. Only a synthetic
            // pre-correction orig_layer may pair with a native-completed layer
            // carrying its revised text markers; any other attempt by a reopened
            // or native-completed layer to attach to an earlier episode is refused.
            let raw_matched_marker = if let Some(tag) = completion.completion_episode {
                layer_marker_by_tag.get(&tag).copied()
            } else if record_has_reopen {
                layer_marker_untagged_by_last
                    .get(&(ep_key.clone(), shared.summary.clone()))
                    .copied()
                    .filter(|&idx| {
                        !explicitly_tagged_episodes.contains(&idx)
                            && episodes[idx].revisions.last() == Some(&shared)
                    })
            } else {
                layer_marker_untagged
                    .get(&ep_key)
                    .copied()
                    .filter(|&idx| !explicitly_tagged_episodes.contains(&idx))
            };
            let matched_marker = if let Some(idx) = raw_matched_marker {
                if (record_has_reopen || has_native_completed) && idx < episodes_before_layer {
                    let can_pair_synthetic_orig = episodes[idx].synthetic_orig_only
                        && idx + 1 == episodes_before_layer
                        && prev_completion_layer_ep == Some(idx)
                        && has_native_completed
                        && !record_reopened_after_last_completion
                        && (!reopened_before_any_completion || idx > 0)
                        && episodes[idx].revisions.len() >= 2
                        && episodes[idx].revisions.last() == Some(&shared);
                    let can_carry_reported_wrapper = !report_positions.contains_key(*record_id)
                        && last_completion_event == Some("completion_reported")
                        && !record_reopened_after_last_completion
                        && (!reopened_before_any_completion || idx > 0)
                        && prev_completion_layer_ep == Some(idx)
                        && prev_completion_layer_last.as_ref() == Some(&shared);
                    if can_pair_synthetic_orig || can_carry_reported_wrapper {
                        Some(idx)
                    } else if completion.completion_episode.is_some() {
                        return Err(StoreError::InvalidWorkProjection(
                            "conflicting completion episode ordinal reuse".into(),
                        ));
                    } else {
                        None
                    }
                } else {
                    Some(idx)
                }
            } else {
                None
            };
            if let Some(idx) = matched_marker {
                if completion.completion_episode.is_some()
                    && (episodes[idx].revisions[0].completed_at != shared.completed_at
                        || episodes[idx].revisions[0].actor != shared.actor)
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
                if let Some(tag) = completion.completion_episode {
                    if episodes[idx].snapshot_episode.is_none() {
                        episodes[idx].snapshot_episode = Some(tag);
                        used_ordinals.insert(tag);
                        tag_to_ep.insert(tag, idx);
                    }
                    explicitly_tagged_episodes.insert(idx);
                    if active_untagged_by_key.get(&ep_key) == Some(&idx) {
                        active_untagged_by_key.remove(&ep_key);
                    }
                    if let Some(set) = untagged_by_key.get_mut(&ep_key) {
                        set.remove(&idx);
                    }
                }
                let completion_segment = last_completion_segment.unwrap_or(lifecycle_segment);
                episodes[idx].synthetic_orig_only = false;
                episodes[idx].restored_layers.push((
                    (*record_id).clone(),
                    record.generation_index,
                    completion.summary.clone(),
                ));
                episodes[idx]
                    .restored_layer_segments
                    .insert((record.generation_index, completion_segment));
                record_owned_epoch(
                    &mut episodes[idx].restored_owned_epochs,
                    epoch_base.saturating_add(completion_segment),
                    record.generation_index,
                    &mut work_units,
                );
                layer_to_ep.insert((*record_id).clone(), idx);
                episodes[idx].push_revision(shared);
                last_completion_layer_ep = Some(idx);
            } else if !report_positions.contains_key(*record_id)
                && !record_reopened_after_last_completion
                && let Some(prev_idx) = prev_completion_layer_ep
                && ((last_completion_event == Some("completion_reported")
                    && (!reopened_before_any_completion || prev_idx > 0))
                    || (last_completion_event.is_none()
                        && !record_has_reopen
                        && !has_native_completed))
                && completion
                    .completion_episode
                    .is_none_or(|tag| episodes[prev_idx].episode_id(prev_idx) == tag)
                && prev_completion_layer_last.as_ref() == Some(&shared)
            {
                let completion_segment = last_completion_segment.unwrap_or(lifecycle_segment);
                let prev = &mut episodes[prev_idx];
                prev.synthetic_orig_only = false;
                if let Some(tag) = completion.completion_episode {
                    if prev.snapshot_episode.is_none() {
                        prev.snapshot_episode = Some(tag);
                        used_ordinals.insert(tag);
                        tag_to_ep.insert(tag, prev_idx);
                    }
                    explicitly_tagged_episodes.insert(prev_idx);
                    if active_untagged_by_key.get(&ep_key) == Some(&prev_idx) {
                        active_untagged_by_key.remove(&ep_key);
                    }
                    if let Some(set) = untagged_by_key.get_mut(&ep_key) {
                        set.remove(&prev_idx);
                    }
                }
                prev.restored_layers.push((
                    (*record_id).clone(),
                    record.generation_index,
                    completion.summary.clone(),
                ));
                prev.restored_layer_segments
                    .insert((record.generation_index, completion_segment));
                record_owned_epoch(
                    &mut prev.restored_owned_epochs,
                    epoch_base.saturating_add(completion_segment),
                    record.generation_index,
                    &mut work_units,
                );
                layer_to_ep.insert((*record_id).clone(), prev_idx);
                last_completion_layer_ep = Some(prev_idx);
            } else {
                let completion_segment = last_completion_segment.unwrap_or(lifecycle_segment);
                if let Some(tag) = completion.completion_episode
                    && tag_to_ep.contains_key(&tag)
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "conflicting completion episode ordinal reuse".into(),
                    ));
                }
                let idx = episodes.len();
                let snapshot_episode = match completion.completion_episode {
                    Some(tag) => {
                        used_ordinals.insert(tag);
                        max_episode_id = Some(max_episode_id.map_or(tag, |m| m.max(tag)));
                        explicitly_tagged_episodes.insert(idx);
                        Some(tag)
                    }
                    None => {
                        if used_ordinals.contains(&idx) {
                            Some(allocate_lowest_unused_ordinal(
                                &mut used_ordinals,
                                &mut max_episode_id,
                                &mut next_free_cursor,
                                &mut work_units,
                            )?)
                        } else {
                            used_ordinals.insert(idx);
                            None
                        }
                    }
                };
                let (start_position, end_position) = report_positions
                    .get(*record_id)
                    .copied()
                    .unwrap_or_else(|| (0, next_reopen(0)));
                let synthetic_orig_only = record.history.events.is_empty()
                    && record.history.notes.is_empty()
                    && record.history.source_notices.is_empty()
                    && !report_positions.contains_key(*record_id);
                let mut restored_owned_epochs = BTreeMap::new();
                record_owned_epoch(
                    &mut restored_owned_epochs,
                    epoch_base.saturating_add(completion_segment),
                    record.generation_index,
                    &mut work_units,
                );
                let ep = CompletionEpisode {
                    seal_id: None,
                    snapshot_episode,
                    restored_layers: vec![(
                        (*record_id).clone(),
                        record.generation_index,
                        completion.summary.clone(),
                    )],
                    restored_marker_events: Vec::new(),
                    restored_owned_epochs,
                    restored_layer_segments: std::collections::BTreeSet::from([(
                        record.generation_index,
                        completion_segment,
                    )]),
                    start_position,
                    end_position,
                    revisions: vec![shared],
                    synthetic_orig_only,
                };
                let ep_id = ep.episode_id(idx);
                let is_untagged = completion.completion_episode.is_none();
                episodes.push(ep);
                tag_to_ep.insert(ep_id, idx);
                layer_to_ep.insert((*record_id).clone(), idx);
                if is_untagged {
                    if !record_reopened_after_last_completion {
                        active_untagged_by_key.insert(ep_key.clone(), idx);
                    }
                    untagged_by_key.entry(ep_key).or_default().insert(idx);
                }
                last_completion_layer_ep = Some(idx);
            }
        } else if record_has_reopen {
            last_completion_layer_ep = None;
        }
        current_epoch = current_epoch.saturating_add(lifecycle_segment);
    }
    Ok(RestoredEpisodeReplay {
        episodes,
        max_episode_id,
        generation_epoch_base,
        work_units,
    })
}

pub(super) const COMPLETION_PLANNING_MEMBERS_BOUNDED_SQL: &str =
    "SELECT member.position, member.record_id, entry.object_id, entry.object_kind
     FROM work_task_sync_planning_members AS member
     LEFT JOIN work_feed_entries AS entry
       ON entry.feed_kind = 'project'
      AND entry.feed_id = member.project_id
      AND entry.position = member.position
     WHERE member.project_id = ?1
       AND member.work_id = ?2
       AND member.position >= ?3
       AND member.position < ?4
     ORDER BY member.position";

pub(super) const COMPLETION_PLANNING_MEMBERS_UNBOUNDED_SQL: &str =
    "SELECT member.position, member.record_id, entry.object_id, entry.object_kind
     FROM work_task_sync_planning_members AS member
     LEFT JOIN work_feed_entries AS entry
       ON entry.feed_kind = 'project'
      AND entry.feed_id = member.project_id
      AND entry.position = member.position
     WHERE member.project_id = ?1
       AND member.work_id = ?2
       AND member.position >= ?3
     ORDER BY member.position";

struct ResolvedCompletionEpisodes {
    episodes: Vec<CompletionEpisode>,
    used_ordinals: std::collections::BTreeSet<usize>,
    generation_epoch_base: BTreeMap<usize, usize>,
}

pub(in crate::storage) fn completion_episodes(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Vec<CompletionEpisode>, StoreError> {
    completion_episodes_with_reserved(connection, id).map(|resolved| resolved.episodes)
}

fn completion_episodes_with_reserved(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<ResolvedCompletionEpisodes, StoreError> {
    #[cfg(test)]
    COMPLETION_EPISODES_CALLS.with(|count| count.set(count.get() + 1));
    super::super::query::on_one_snapshot(connection, |connection| {
        let item = match super::super::query::load_work_item(connection, id) {
            Ok(item) => item,
            Err(StoreError::WorkNotFound(_)) => {
                return Ok(ResolvedCompletionEpisodes {
                    episodes: Vec::new(),
                    used_ordinals: std::collections::BTreeSet::new(),
                    generation_epoch_base: BTreeMap::new(),
                });
            }
            Err(error) => return Err(error),
        };
        let records = crate::storage::graph_snapshot::restored_records_on(connection, id)?;
        let durable_bounds = super::super::query::durable_episode_bounds(connection, id)?;
        let durable_head = durable_bounds
            .as_ref()
            .and_then(super::super::query::DurableEpisodeBounds::latest_restored_head);
        let projected_head = records
            .last()
            .map(|(record_id, _, record)| {
                i64::try_from(record.generation_index)
                    .map(|g| (g, record_id))
                    .map_err(|_| {
                        StoreError::InvalidWorkProjection(
                            "restored generation exceeds SQLite range".into(),
                        )
                    })
            })
            .transpose()?;
        if durable_head != projected_head {
            return Err(StoreError::InvalidWorkProjection(
                "restored record projection disagrees with durable restored head".into(),
            ));
        }
        let lifecycle_events = super::super::query::completion_lifecycle_events_for_item(
            connection,
            &item.project_id,
            id,
        )?;
        if records.is_empty() && lifecycle_events.is_empty() {
            return Ok(ResolvedCompletionEpisodes {
                episodes: Vec::new(),
                used_ordinals: std::collections::BTreeSet::new(),
                generation_epoch_base: BTreeMap::new(),
            });
        }
        let mut report_positions = BTreeMap::<ObjectId, (i64, Option<i64>)>::new();
        let mut reopen_positions = Vec::new();
        let mut local_work = 0usize;
        for (pos, _, event) in &lifecycle_events {
            if matches!(event.transition, crate::WorkTransition::Reopened { .. }) {
                reopen_positions.push(*pos);
            }
        }
        let next_reopen = |start: i64| -> Option<i64> {
            let idx = reopen_positions.partition_point(|&pos| pos <= start);
            reopen_positions.get(idx).copied()
        };
        let record_ids: std::collections::HashSet<&ObjectId> =
            records.iter().map(|(record_id, _, _)| record_id).collect();
        for (pos, _, event) in &lifecycle_events {
            if let crate::WorkTransition::CompletionReported { record } = &event.transition {
                if !record_ids.contains(record) {
                    return Err(StoreError::InvalidWorkProjection(
                        "restored completion report record is missing from projection".into(),
                    ));
                }
                local_work = local_work.saturating_add(1);
                report_positions.insert(record.clone(), (*pos, next_reopen(*pos)));
            }
        }
        let restored_refs: Vec<(&ObjectId, &crate::RestoredRecord)> = records
            .iter()
            .map(|(record_id, _, record)| (record_id, record))
            .collect();
        let RestoredEpisodeReplay {
            mut episodes,
            mut max_episode_id,
            generation_epoch_base,
            ..
        } = append_restored_episodes(
            &restored_refs,
            &report_positions,
            next_reopen,
            Some((connection, &item)),
        )?;
        let mut used_ordinals: std::collections::BTreeSet<usize> = episodes
            .iter()
            .enumerate()
            .map(|(idx, ep)| ep.episode_id(idx))
            .collect();
        for (_, _, record) in &records {
            if let Some(ep) = record
                .history
                .completion
                .as_ref()
                .and_then(|c| c.completion_episode)
            {
                used_ordinals.insert(ep);
            }
            for event in &record.history.events {
                if let Some(ep) = event.completion_episode {
                    used_ordinals.insert(ep);
                }
            }
        }

        // Canonical native completion events.
        let mut native_free_cursor = 0usize;
        for (pos, _, event) in &lifecycle_events {
            let crate::WorkTransition::Completed { seal } = &event.transition else {
                continue;
            };
            local_work = local_work.saturating_add(1);
            if let Some(completion) =
                crate::storage::graph_snapshot::original_completion_from_events(
                    connection,
                    &event.work,
                    std::slice::from_ref(event),
                    &records,
                )?
            {
                let shared = crate::task_sync::SharedCompletion {
                    summary: completion.summary,
                    completed_at: completion.completed_at,
                    actor: crate::task_sync::SharedActor::from_actor(&completion.actor),
                };
                let assigned_ep =
                    if max_episode_id.is_some() || used_ordinals.contains(&episodes.len()) {
                        Some(allocate_unused_ordinal(
                            &mut used_ordinals,
                            &mut max_episode_id,
                            episodes.len(),
                            &mut native_free_cursor,
                            &mut local_work,
                        )?)
                    } else {
                        used_ordinals.insert(episodes.len());
                        None
                    };
                episodes.push(CompletionEpisode {
                    seal_id: Some(seal.clone()),
                    snapshot_episode: assigned_ep,
                    restored_layers: Vec::new(),
                    restored_marker_events: Vec::new(),
                    restored_owned_epochs: BTreeMap::new(),
                    restored_layer_segments: std::collections::BTreeSet::new(),
                    start_position: *pos,
                    end_position: next_reopen(*pos),
                    revisions: vec![shared],
                    synthetic_orig_only: false,
                });
            }
        }

        if episodes.is_empty() {
            #[cfg(test)]
            LOCAL_EPISODE_WORK.with(|work| work.set(work.get().saturating_add(local_work)));
            return Ok(ResolvedCompletionEpisodes {
                episodes: Vec::new(),
                used_ordinals,
                generation_epoch_base,
            });
        }

        // Attach admitted planning documents strictly within each local
        // completion episode's [start_position, end_position) feed window so
        // distinct episodes never collide across a reopen boundary. Restored
        // items (`item.restored == true`) already record each reported/restored
        // revision as a layer in `work_restored_records`, while native items
        // (`!item.restored`) and native seals (`seal_id.is_some()`) derive
        // shared revisions from admitted planning documents in their window.
        let needs_planning_window = |ep: &CompletionEpisode| {
            ep.seal_id.is_some() || (!item.restored && ep.start_position > 0)
        };
        let mut windows: Vec<(i64, usize)> = episodes
            .iter()
            .enumerate()
            .filter(|(_, ep)| needs_planning_window(ep))
            .map(|(idx, ep)| (ep.start_position, idx))
            .collect();
        if !windows.is_empty() {
            windows.sort_by_key(|&(start, idx)| (start, idx));
            // Coalesce episode windows into disjoint [start, end) ranges so SQLite
            // uses exact bounded PK range seeks for closed windows and skips open
            // gaps and post-reopen history entirely.
            let mut intervals: Vec<(i64, Option<i64>)> = Vec::new();
            for &(start, idx) in &windows {
                let end = episodes[idx].end_position;
                match intervals.last_mut() {
                    Some((_, None)) => {}
                    Some(last @ (_, Some(_)))
                        if last.1.is_some_and(|last_end| start <= last_end) =>
                    {
                        match (last.1, end) {
                            (Some(last_end), Some(new_end)) if new_end > last_end => {
                                last.1 = Some(new_end);
                            }
                            (_, Some(_)) => {}
                            (_, None) => {
                                last.1 = None;
                            }
                        }
                    }
                    _ => intervals.push((start, end)),
                }
            }
            let work_id_str = id.0.to_string();
            let mut rows: Vec<(i64, String, Option<String>, Option<String>)> = Vec::new();
            for (start, end) in intervals {
                if let Some(end) = end {
                    let missing_durable: bool = connection
                        .prepare_cached(
                            "SELECT EXISTS(
                                 SELECT 1
                                 FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
                                 JOIN work_feed_entries AS entry
                                   ON entry.feed_kind = 'project'
                                  AND entry.feed_id = task.project_id
                                  AND entry.position = task.position
                                 LEFT JOIN work_task_sync_planning_members AS member
                                   ON member.project_id = task.project_id
                                  AND member.work_id = task.work_id
                                  AND member.position = task.position
                                 WHERE task.project_id = ?1
                                   AND task.work_id = ?2
                                   AND task.position >= ?3
                                   AND task.position < ?4
                                   AND task.is_planning = 1
                                   AND entry.object_kind = 'task_sync_import_planning'
                                   AND member.record_id IS NULL
                             )",
                        )?
                        .query_row(
                            rusqlite::params![item.project_id.0, work_id_str, start, end],
                            |row| row.get(0),
                        )?;
                    if missing_durable {
                        return Err(super::invalid(
                            "durable planning membership table is missing an affected task position",
                        ));
                    }
                    let mut stmt =
                        connection.prepare_cached(COMPLETION_PLANNING_MEMBERS_BOUNDED_SQL)?;
                    let mapped = stmt.query_map(
                        rusqlite::params![item.project_id.0, work_id_str, start, end],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                            ))
                        },
                    )?;
                    for row in mapped {
                        rows.push(row?);
                    }
                } else {
                    let missing_durable: bool = connection
                        .prepare_cached(
                            "SELECT EXISTS(
                                 SELECT 1
                                 FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
                                 JOIN work_feed_entries AS entry
                                   ON entry.feed_kind = 'project'
                                  AND entry.feed_id = task.project_id
                                  AND entry.position = task.position
                                 LEFT JOIN work_task_sync_planning_members AS member
                                   ON member.project_id = task.project_id
                                  AND member.work_id = task.work_id
                                  AND member.position = task.position
                                 WHERE task.project_id = ?1
                                   AND task.work_id = ?2
                                   AND task.position >= ?3
                                   AND task.is_planning = 1
                                   AND entry.object_kind = 'task_sync_import_planning'
                                   AND member.record_id IS NULL
                             )",
                        )?
                        .query_row(
                            rusqlite::params![item.project_id.0, work_id_str, start],
                            |row| row.get(0),
                        )?;
                    if missing_durable {
                        return Err(super::invalid(
                            "durable planning membership table is missing an affected task position",
                        ));
                    }
                    let mut stmt =
                        connection.prepare_cached(COMPLETION_PLANNING_MEMBERS_UNBOUNDED_SQL)?;
                    let mapped = stmt.query_map(
                        rusqlite::params![item.project_id.0, work_id_str, start],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                            ))
                        },
                    )?;
                    for row in mapped {
                        rows.push(row?);
                    }
                }
            }
            let mut upper = 0usize;
            for (position, raw_record, feed_object_id, feed_object_kind) in rows {
                if feed_object_id.as_deref() != Some(raw_record.as_str())
                    || feed_object_kind.as_deref() != Some(super::folder::IMPORT_PLANNING_KIND)
                {
                    return Err(super::invalid(
                        "shared planning membership disagrees with project feed",
                    ));
                }
                let record = ObjectId::from_stored(raw_record)
                    .ok_or_else(|| super::invalid("shared planning record identity is invalid"))?;
                let planning = origin::planning_record_cached_or_direct(
                    connection,
                    &record,
                    &item.project_id,
                )?;
                let change = planning
                    .record
                    .changes
                    .get(&id)
                    .ok_or_else(|| super::invalid("shared planning document is missing"))?;
                let coverage_present: bool = connection
                    .prepare_cached(
                        "SELECT EXISTS(
                             SELECT 1 FROM work_project_feed_coverage
                             WHERE project_id=?1 AND position=?2
                         )",
                    )?
                    .query_row(rusqlite::params![item.project_id.0, position], |row| {
                        row.get(0)
                    })?;
                if !coverage_present {
                    return Err(super::invalid(
                        "shared planning feed coverage projection is missing",
                    ));
                }
                let affected_present: bool = connection
                    .prepare_cached(
                        "SELECT EXISTS(
                             SELECT 1 FROM work_project_feed_tasks
                             WHERE project_id=?1 AND work_id=?2 AND position=?3 AND is_planning = 1
                         )",
                    )?
                    .query_row(
                        rusqlite::params![item.project_id.0, work_id_str, position],
                        |row| row.get(0),
                    )?;
                if !affected_present {
                    return Err(super::invalid(
                        "shared planning affected-task projection is missing",
                    ));
                }
                let member: Option<Option<Vec<u8>>> = rusqlite::OptionalExtension::optional(
                    connection
                        .prepare_cached(
                            "SELECT document_json FROM work_task_sync_document_members
                             WHERE record_id=?1 AND work_id=?2",
                        )?
                        .query_row(rusqlite::params![record.as_str(), work_id_str], |row| {
                            row.get::<_, Option<Vec<u8>>>(0)
                        }),
                )?;
                let Some(bytes) = member else {
                    return Err(super::invalid(
                        "shared planning member projection is missing",
                    ));
                };
                let document = match (change, bytes) {
                    (Some(document), Some(bytes)) => {
                        if serde_json::from_slice::<TaskDocument>(&bytes)? != *document {
                            return Err(super::invalid(
                                "shared planning projection differs from canonical document",
                            ));
                        }
                        document
                    }
                    (None, None) => continue,
                    (Some(_), None) | (None, Some(_)) => {
                        return Err(super::invalid(
                            "shared planning projection differs from canonical document",
                        ));
                    }
                };
                while upper < windows.len() && windows[upper].0 <= position {
                    upper += 1;
                    local_work = local_work.saturating_add(1);
                }
                if let Some(completion) = &document.completion {
                    // Because `end_position = next_reopen(start_position)` is
                    // monotonically non-decreasing in `start_position`, the
                    // first window in reverse order whose `end_position <= position`
                    // proves no earlier window can contain `position`.
                    for &(_, ep_idx) in windows[..upper].iter().rev() {
                        local_work = local_work.saturating_add(1);
                        let ep = &mut episodes[ep_idx];
                        if ep.end_position.is_some_and(|end| position >= end) {
                            break;
                        }
                        if ep.revisions[0].completed_at == completion.completed_at
                            && ep.revisions[0].actor == completion.actor
                        {
                            ep.push_revision(completion.clone());
                            break;
                        }
                    }
                }
            }
        }
        if item.lifecycle == crate::WorkLifecycle::Completed
            && let Some(document) = retained_with_notes(connection, &item, false)?
            && let Some(completion) = document.completion
            && let Some(ep) = episodes.iter_mut().rev().find(|ep| {
                ep.seal_id.is_none()
                    && ep.start_position == 0
                    && ep.end_position.is_none()
                    && ep.revisions[0].completed_at == completion.completed_at
                    && ep.revisions[0].actor == completion.actor
            })
        {
            ep.push_revision(completion);
        }
        #[cfg(test)]
        LOCAL_EPISODE_WORK.with(|work| work.set(work.get().saturating_add(local_work)));
        Ok(ResolvedCompletionEpisodes {
            episodes,
            used_ordinals,
            generation_epoch_base,
        })
    })
}

#[cfg(test)]
pub(in crate::storage) fn completion_revision_groups(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Vec<Vec<crate::task_sync::SharedCompletion>>, StoreError> {
    Ok(completion_episodes(connection, id)?
        .into_iter()
        .map(|episode| episode.revisions)
        .collect())
}

#[cfg(test)]
fn completion_text_correction_on(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Option<(String, String)>, StoreError> {
    let mut cached_episodes = None;
    let mut episodes_errored = false;
    completion_text_correction_with_cache(
        connection,
        id,
        &mut cached_episodes,
        &mut episodes_errored,
    )
}

fn completion_text_correction_with_cache(
    connection: &Connection,
    id: crate::WorkId,
    cached_episodes: &mut Option<(Vec<CompletionEpisode>, BTreeMap<usize, usize>)>,
    episodes_errored: &mut bool,
) -> Result<Option<(String, String)>, StoreError> {
    let item = match super::super::query::load_work_item(connection, id) {
        Ok(item) => item,
        Err(StoreError::WorkNotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if item.lifecycle != crate::WorkLifecycle::Completed {
        return Ok(None);
    }
    let Some((_, original)) = current_original_completion(connection, id)? else {
        return Ok(None);
    };
    let has_sync_state = item.restored
        || item.created_by.source_tool.as_deref() == Some(super::IMPORT_TOOL)
        || connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_task_sync_baseline WHERE project_id=?1 AND work_id=?2)",
            rusqlite::params![item.project_id.0, id.0.to_string()],
            |row| row.get::<_, bool>(0),
        )?;
    if !has_sync_state {
        return Ok(None);
    }
    let original_actor = crate::task_sync::SharedActor::from_actor(&original.actor);
    if cached_episodes.is_none() {
        match completion_episodes_with_reserved(connection, id) {
            Ok(resolved) => {
                *cached_episodes = Some((resolved.episodes, resolved.generation_epoch_base));
            }
            Err(error) => {
                *episodes_errored = true;
                return Err(error);
            }
        }
    }
    let episodes = cached_episodes
        .as_ref()
        .map_or(&[][..], |(episodes, _)| episodes.as_slice());
    let shared = retained_with_notes(connection, &item, false)?.and_then(|task| task.completion);
    if let Some(candidate) = shared.filter(|shared| {
        shared.completed_at == original.completed_at
            && shared.actor == original_actor
            && shared.summary != original.summary
    }) && let Some(current) =
        revised_completion_text_from_episodes(episodes, &original, &original_actor, &candidate)
    {
        return Ok(Some((original.summary, current)));
    }
    // A graph transfer retains both historical generations without transferring
    // the task-sync baseline. Match only the current episode's explicit revision
    // chain, never an unrelated episode that merely shares actor and timestamp.
    if let Some((_, ep)) = episodes.iter().enumerate().rev().find(|(idx, ep)| {
        ep.end_position.is_none()
            && original
                .completion_episode
                .is_none_or(|tag| ep.episode_id(*idx) == tag)
            && ep.revisions[0].completed_at == original.completed_at
            && ep.revisions[0].actor == original_actor
    }) && let Some(current) = ep.revisions.last()
        && ep.revisions[0].summary != current.summary
    {
        return Ok(Some((
            ep.revisions[0].summary.clone(),
            current.summary.clone(),
        )));
    }
    Ok(None)
}

/// Current completion for comparison with an immutable historical record.
#[cfg(test)]
pub(in crate::storage) fn current_completion(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Option<crate::WorkGraphSnapshotCompletion>, StoreError> {
    super::super::query::on_one_snapshot(connection, |connection| {
        let Some((item, mut completion)) = current_original_completion(connection, id)? else {
            return Ok(None);
        };
        if let Some(text) = revised_completion_text(connection, &item, &completion)? {
            completion.summary = text;
        }
        Ok(Some(completion))
    })
}

fn current_original_completion(
    connection: &Connection,
    id: crate::WorkId,
) -> Result<Option<(WorkItem, crate::WorkGraphSnapshotCompletion)>, StoreError> {
    let item = match super::super::query::load_work_item(connection, id) {
        Ok(item) => item,
        Err(StoreError::WorkNotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if item.lifecycle != crate::WorkLifecycle::Completed {
        return Ok(None);
    }
    let events = super::super::query::completion_lifecycle_events_for_item(
        connection,
        &item.project_id,
        id,
    )?
    .into_iter()
    .map(|(_, _, event)| event)
    .collect::<Vec<_>>();
    let Some(original) = crate::storage::graph_snapshot::original_completion_from_events_indexed(
        connection, &item, &events,
    )?
    else {
        return Ok(None);
    };
    Ok(Some((item, original)))
}

#[cfg(test)]
thread_local! {
    pub(super) static NOTE_ENUMERATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static WITHDRAWAL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SUPERSESSION_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SUPERSESSION_LOOKUP_WORK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static COMPLETION_EPISODES_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static LOCAL_EPISODE_WORK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static IDENTITY_WITNESS_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn retained_with_notes(
    connection: &Connection,
    item: &WorkItem,
    needs_notes: bool,
) -> Result<Option<TaskDocument>, StoreError> {
    Ok(retained_with_notes_and_record(connection, item, needs_notes)?.map(|(doc, _)| doc))
}

fn retained_with_notes_and_record(
    connection: &Connection,
    item: &WorkItem,
    needs_notes: bool,
) -> Result<Option<(TaskDocument, Option<ObjectId>)>, StoreError> {
    let initial = origin::for_item(connection, item)?.map(|origin| origin.task);
    let entry =
        baseline::entries(connection, &item.project_id, [item.work_id])?.remove(&item.work_id);
    // Always cross-check the rebuildable baseline row against the single newest
    // task-keyed durable planning member (`ORDER BY position DESC LIMIT 1`),
    // including its exact document/tombstone payload and `include_notes` flag,
    // so a deleted, stale, or tampered `work_task_sync_baseline` row fails
    // closed in O(1) without decoding the full prior planning batch blob.
    let work_id_str = item.work_id.0.to_string();
    let newest_durable: Option<(i64, String, Option<Vec<u8>>, i64)> = connection
        .prepare_cached(
            "SELECT position, record_id, document_json, include_notes
             FROM work_task_sync_planning_members
             WHERE project_id = ?1
               AND work_id = ?2
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(rusqlite::params![item.project_id.0, &work_id_str], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .optional()?;
    let next = match (entry, newest_durable) {
        (
            Some(entry),
            Some((durable_pos, durable_rec, durable_doc_bytes, durable_include_notes)),
        ) if entry.position == durable_pos && entry.record.as_str() == durable_rec => {
            let durable_doc = durable_doc_bytes
                .as_deref()
                .map(serde_json::from_slice::<TaskDocument>)
                .transpose()?;
            if durable_doc != entry.document {
                return Err(super::invalid(
                    "retained shared task baseline disagrees with canonical planning document",
                ));
            }
            if entry.document.is_none() {
                // Removing exchange membership retires shared planning, not historical
                // prose or the immutable detail locators already issued for this item.
                last_admitted_document(connection, item)?
            } else {
                let include_notes = if needs_notes {
                    durable_include_notes != 0
                } else {
                    true
                };
                entry
                    .document
                    .map(|document| (document, include_notes, entry.record))
            }
        }
        (None, None) => None,
        _ => {
            return Err(super::invalid(
                "retained shared task baseline disagrees with durable planning membership",
            ));
        }
    };
    let retained = match (initial, next) {
        (Some(before), Some((mut after, include_notes, record))) => {
            if !include_notes {
                let previous = last_noted_document(connection, item)?.unwrap_or(before.clone());
                after.notes = previous.notes;
            }
            merge_activity(&mut after.activity, before.activity)?;
            Some((after, Some(record)))
        }
        (Some(before), None) => Some((before, None)),
        (None, Some((mut after, include_notes, record))) => {
            if !include_notes && let Some(previous) = last_noted_document(connection, item)? {
                after.notes = previous.notes;
            }
            Some((after, Some(record)))
        }
        (None, None) => None,
    };
    Ok(retained)
}

fn last_noted_document(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<TaskDocument>, StoreError> {
    let Some((record, document)) =
        baseline::last_noted_document(connection, &item.project_id, item.work_id)?
    else {
        return Ok(None);
    };
    let work_id_str = item.work_id.0.to_string();
    let durable: Option<(Option<Vec<u8>>, i64)> = connection
        .prepare_cached(
            "SELECT document_json, include_notes
             FROM work_task_sync_planning_members
             WHERE project_id = ?1
               AND work_id = ?2
               AND record_id = ?3
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(
            rusqlite::params![item.project_id.0, &work_id_str, record.as_str()],
            |row| Ok((row.get::<_, Option<Vec<u8>>>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    let Some((Some(canonical_bytes), include_notes)) = durable else {
        return Err(super::invalid(
            "last noted projection references missing task document",
        ));
    };
    let canonical: TaskDocument = serde_json::from_slice(&canonical_bytes)?;
    if include_notes == 0 || canonical != document {
        return Err(super::invalid(
            "last noted projection differs from canonical document",
        ));
    }
    Ok(Some(document))
}

fn last_admitted_document(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<(TaskDocument, bool, ObjectId)>, StoreError> {
    let work_id_str = item.work_id.0.to_string();
    let mut durable_stmt = connection.prepare_cached(
        "SELECT position, record_id, document_json, include_notes
         FROM work_task_sync_planning_members
         WHERE project_id = ?1 AND work_id = ?2
         ORDER BY position DESC",
    )?;
    let mut durable_rows =
        durable_stmt.query_map(rusqlite::params![item.project_id.0, &work_id_str], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
    let mut task_stmt = connection.prepare_cached(
        "SELECT task.position, entry.object_id
         FROM work_project_feed_tasks AS task INDEXED BY work_project_feed_tasks_planning
         JOIN work_feed_entries AS entry
           ON entry.feed_kind = 'project'
          AND entry.feed_id = task.project_id
          AND entry.position = task.position
         WHERE task.project_id = ?1
           AND task.work_id = ?2
           AND task.is_planning = 1
           AND entry.object_kind = ?3
         ORDER BY task.position DESC",
    )?;
    let mut task_rows = task_stmt.query_map(
        rusqlite::params![
            item.project_id.0,
            &work_id_str,
            super::folder::IMPORT_PLANNING_KIND
        ],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?;
    loop {
        match (durable_rows.next(), task_rows.next()) {
            (None, None) => return Ok(None),
            (Some(row), None) => {
                let _ = row?;
                return Err(super::invalid(
                    "shared planning affected-task projection is missing",
                ));
            }
            (None, Some(row)) => {
                let _ = row?;
                return Err(super::invalid(
                    "durable planning membership table is missing an affected task position",
                ));
            }
            (Some(durable), Some(task)) => {
                let (d_pos, d_id, durable_doc_bytes, durable_include_notes) = durable?;
                let (t_pos, t_id) = task?;
                if d_pos > t_pos {
                    return Err(super::invalid(
                        "shared planning affected-task projection is missing",
                    ));
                }
                if t_pos > d_pos {
                    return Err(super::invalid(
                        "durable planning membership table is missing an affected task position",
                    ));
                }
                if d_id != t_id {
                    return Err(super::invalid(
                        "retired shared history membership disagrees with project feed",
                    ));
                }
                let record = ObjectId::from_stored(d_id).ok_or_else(|| {
                    super::invalid("retired shared history record identity is invalid")
                })?;
                let change = durable_doc_bytes
                    .as_deref()
                    .map(serde_json::from_slice::<TaskDocument>)
                    .transpose()?;
                let member: Option<Option<Vec<u8>>> = connection
                    .prepare_cached(
                        "SELECT document_json FROM work_task_sync_document_members
                         WHERE record_id = ?1 AND work_id = ?2",
                    )?
                    .query_row(rusqlite::params![record.as_str(), &work_id_str], |row| {
                        row.get::<_, Option<Vec<u8>>>(0)
                    })
                    .optional()?;
                let Some(bytes) = member else {
                    return Err(super::invalid(
                        "retired shared history projection is missing",
                    ));
                };
                match (change, bytes) {
                    (Some(document), Some(bytes)) => {
                        if serde_json::from_slice::<TaskDocument>(&bytes)? != document {
                            return Err(super::invalid(
                                "retired shared history projection differs from canonical document",
                            ));
                        }
                        return Ok(Some((document, durable_include_notes != 0, record)));
                    }
                    (None, None) => {}
                    (Some(_), None) | (None, Some(_)) => {
                        return Err(super::invalid(
                            "retired shared history projection differs from canonical document",
                        ));
                    }
                }
            }
        }
    }
}

/// Explicit exchange capture may consult confirmed Git publication witnesses.
/// Ordinary note/detail/history/graph reads use `retained` and stay in SQLite.
pub(super) fn retained_for_capture(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<TaskDocument>, StoreError> {
    retained_for_capture_with_notes(connection, item, true)
}

pub(super) fn retained_for_activity_capture(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<TaskDocument>, StoreError> {
    retained_for_capture_with_notes(connection, item, false)
}

fn retained_for_capture_with_notes(
    connection: &Connection,
    item: &WorkItem,
    needs_notes: bool,
) -> Result<Option<TaskDocument>, StoreError> {
    let mut retained = retained_with_notes(connection, item, needs_notes)?;
    let events = super::query::canonical_work_event_records_for_item(connection, item.work_id)?;
    let native_notes: bool = needs_notes
        && connection.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM ({}) notes)",
                super::super::notes::NOTE_OBJECTS
            ),
            [item.work_id.0.to_string()],
            |row| row.get(0),
        )?;
    if !native_notes
        && !events.iter().any(|(_, event)| {
            matches!(
                event.transition,
                crate::WorkTransition::Claimed { .. } | crate::WorkTransition::HandedOff { .. }
            )
        })
    {
        return Ok(retained);
    }
    let withdrawn = if native_notes {
        withdrawn_note_ids(connection, item)?
    } else {
        std::collections::BTreeSet::new()
    };
    let retained_note_ids: std::collections::BTreeSet<ObjectId> = retained
        .as_ref()
        .map_or_default(|doc| doc.notes.iter().map(|note| note.id.clone()).collect());
    let origin_note_ids: std::collections::BTreeSet<ObjectId> = if native_notes {
        origin::for_item(connection, item)?.map_or_default(|origin| {
            origin
                .task
                .notes
                .iter()
                .map(|note| note.id.clone())
                .collect()
        })
    } else {
        std::collections::BTreeSet::new()
    };
    for mut published in origin::published_members(connection, item)? {
        let mut retained_published_notes = Vec::new();
        if needs_notes && native_notes {
            for note in published.notes {
                let native: bool = connection.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM ({}) notes WHERE notes.hash=?2)",
                        super::super::notes::NOTE_OBJECTS
                    ),
                    rusqlite::params![item.work_id.0.to_string(), note.id.as_str()],
                    |row| row.get(0),
                )?;
                if !native {
                    continue;
                }
                verify_note_withdrawal(
                    connection,
                    item,
                    &note.id,
                    &retained_note_ids,
                    &withdrawn,
                    &origin_note_ids,
                )?;
                if withdrawn.contains(&note.id) {
                    continue;
                }
                super::notes::validate_native_echo(connection, item, &note)?;
                retained_published_notes.push(note);
            }
        }
        published.notes = retained_published_notes;
        let mut activity = ActivityMap::new();
        let local_episodes = if published.activity.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            super::activity::native(item, &events, "")?
        };
        for (alias, entries) in published.activity {
            for (id, notice) in entries {
                if let Some(base) = local_episodes.get(&id) {
                    let mut current = base.clone();
                    current.origin_machine.clone_from(&alias);
                    crate::task_sync::shared::advance(&notice, &current).map_err(refusal)?;
                    activity
                        .entry(alias.clone())
                        .or_default()
                        .insert(id, notice);
                }
            }
        }
        published.activity = activity;
        if let Some(retained) = &mut retained {
            merge_notes(&mut retained.notes, published.notes)?;
            merge_activity(&mut retained.activity, published.activity)?;
        } else {
            retained = Some(published);
        }
    }
    Ok(retained)
}

/// Shared members removed by a later admitted document remain in immutable
/// history, but must not be recreated by a native or publication capture.
pub(super) fn withdrawn_note_ids(
    connection: &Connection,
    item: &WorkItem,
) -> Result<std::collections::BTreeSet<ObjectId>, StoreError> {
    origin::withdrawn_notes(connection, item.work_id, || {
        read_withdrawn_note_ids(connection, item)
    })
}

fn read_withdrawn_note_ids(
    connection: &Connection,
    item: &WorkItem,
) -> Result<std::collections::BTreeSet<ObjectId>, StoreError> {
    #[cfg(test)]
    WITHDRAWAL_SCANS.with(|count| count.set(count.get() + 1));
    let withdrawn = baseline::withdrawn_note_ids(connection, &item.project_id, item.work_id)?;
    let last_noted = baseline::last_noted_document(connection, &item.project_id, item.work_id)?;
    if let Some(entry) =
        baseline::entries(connection, &item.project_id, [item.work_id])?.remove(&item.work_id)
        && let Some(doc) = &entry.document
    {
        let durable: Option<(String, i64)> = connection
            .prepare_cached(
                "SELECT record_id, include_notes
                 FROM work_task_sync_planning_members
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND position = ?3",
            )?
            .query_row(
                rusqlite::params![
                    item.project_id.0,
                    item.work_id.0.to_string(),
                    entry.position
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((_, include_notes)) = durable.filter(|(rec, _)| rec == entry.record.as_str())
        else {
            return Err(super::invalid(
                "retained shared task baseline disagrees with durable planning membership",
            ));
        };
        if include_notes != 0 {
            match &last_noted {
                Some((last_record, last_doc))
                    if *last_record == entry.record && last_doc == doc => {}
                _ => {
                    return Err(super::invalid(
                        "last noted projection is incomplete; run engram doctor --repair-projections",
                    ));
                }
            }
        }
    }
    if let Some((_, last_doc)) = &last_noted
        && last_doc
            .notes
            .iter()
            .any(|note| withdrawn.contains(&note.id))
    {
        return Err(super::invalid(
            "withdrawn note projection contradicts last noted document; run engram doctor --repair-projections",
        ));
    }
    Ok(withdrawn)
}

/// Verifies in O(1) keyed lookups that a note's withdrawal status matches
/// canonical admitted planning records, failing closed when rebuildable
/// withdrawal projections are incomplete, contradictory, or name an unadmitted
/// note.
pub(super) fn verify_note_withdrawal(
    connection: &Connection,
    item: &WorkItem,
    note_id: &ObjectId,
    current_shared_note_ids: &std::collections::BTreeSet<ObjectId>,
    withdrawn: &std::collections::BTreeSet<ObjectId>,
    origin_note_ids: &std::collections::BTreeSet<ObjectId>,
) -> Result<(), StoreError> {
    let is_current = current_shared_note_ids.contains(note_id);
    let is_withdrawn = withdrawn.contains(note_id);
    if is_current && is_withdrawn {
        return Err(super::invalid(
            "withdrawn note projection contradicts current shared notes; run engram doctor --repair-projections",
        ));
    }
    if is_current {
        return Ok(());
    }
    let was_admitted = note_was_admitted_in_history(connection, item, note_id, origin_note_ids)?;
    if !is_withdrawn && was_admitted {
        return Err(super::invalid(
            "withdrawn note projection is incomplete; run engram doctor --repair-projections",
        ));
    }
    if is_withdrawn && !was_admitted {
        return Err(super::invalid(
            "withdrawn note projection names an unadmitted note; run engram doctor --repair-projections",
        ));
    }
    Ok(())
}

fn note_was_admitted_in_history(
    connection: &Connection,
    item: &WorkItem,
    note_id: &ObjectId,
    origin_note_ids: &std::collections::BTreeSet<ObjectId>,
) -> Result<bool, StoreError> {
    if note_was_admitted_on(connection, &item.project_id, item.work_id, note_id)? {
        return Ok(true);
    }
    Ok(origin_note_ids.contains(note_id))
}

pub(super) fn refusal(conflict: crate::task_sync::shared::Conflict) -> StoreError {
    let mut detail = conflict.detail;
    detail.insert_str(0, &format!("{}: ", conflict.reason));
    TaskSyncRefusal::DivergentPlanning.invalid(detail)
}

pub(super) fn merge_notes(
    target: &mut Vec<SharedNote>,
    incoming: impl IntoIterator<Item = SharedNote>,
) -> Result<(), StoreError> {
    let mut notes = target
        .drain(..)
        .map(|note| (note.id.clone(), note))
        .collect::<BTreeMap<_, _>>();
    for note in incoming {
        if let Some(old) = notes.get(&note.id) {
            if old != &note {
                return Err(TaskSyncRefusal::DivergentPlanning
                    .invalid("shared_identity: shared note content differs"));
            }
        } else {
            notes.insert(note.id.clone(), note);
        }
    }
    *target = notes.into_values().collect();
    Ok(())
}

pub(super) fn merge_activity(
    target: &mut ActivityMap,
    incoming: ActivityMap,
) -> Result<(), StoreError> {
    for (machine, entries) in incoming {
        for (id, notice) in entries {
            let existing = target.entry(machine.clone()).or_default();
            if let Some(old) = existing.get(&id) {
                if old.state_revision > notice.state_revision {
                    crate::task_sync::shared::advance(&notice, old).map_err(refusal)?;
                    continue;
                }
                crate::task_sync::shared::advance(old, &notice).map_err(refusal)?;
            }
            existing.insert(id, notice);
        }
    }
    Ok(())
}

/// Every retained identity is immutable in ownership even when its latest
/// activity assertion advances. Indexed member witnesses include updates on
/// native tasks, which never have an import origin.
pub(super) fn validate_identities(
    connection: &Connection,
    task: &TaskDocument,
    project: &crate::ProjectId,
) -> Result<(), StoreError> {
    struct CachedWitness {
        notes: std::collections::HashMap<String, SharedNote>,
        activity: ActivityMap,
    }
    let task_id_str = task.id.0.to_string();
    let incoming_notes: std::collections::HashMap<&str, &SharedNote> = task
        .notes
        .iter()
        .map(|note| (note.id.as_str(), note))
        .collect();
    let mut cached_witnesses: std::collections::HashMap<(String, String), CachedWitness> =
        std::collections::HashMap::new();
    let mut cached_admitted_records: std::collections::HashMap<
        (String, String),
        std::rc::Rc<origin::PlanningRecord>,
    > = std::collections::HashMap::new();
    let mut lookup_stmt = connection.prepare_cached(
        "SELECT member.record_id, member.project_id, member.work_id
         FROM work_task_sync_shared_identity_members identity
         JOIN work_task_sync_document_members member
           ON member.record_id=identity.record_id AND member.work_id=identity.work_id
         WHERE identity.family=?1 AND identity.machine=?2 AND identity.value=?3",
    )?;
    let mut doc_stmt = connection.prepare_cached(
        "SELECT document_json FROM work_task_sync_document_members
         WHERE record_id=?1 AND work_id=?2",
    )?;
    let mut admitted_note_stmt = connection.prepare_cached(
        "SELECT admitted.project_id, admitted.work_id, admitted.record_id, entry.object_kind
         FROM work_task_sync_admitted_notes AS admitted INDEXED BY work_task_sync_admitted_notes_by_note
         LEFT JOIN work_feed_entries AS entry
           ON entry.feed_kind = 'project'
          AND entry.feed_id = admitted.project_id
          AND entry.object_id = admitted.record_id
         WHERE admitted.note_id = ?1",
    )?;
    let mut planning_feed_stmt = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_id = ?2
               AND object_kind = 'task_sync_import_planning'
         )",
    )?;
    for identity in super::closure::documents::document_identities(task) {
        let witnesses = lookup_stmt
            .query_map(
                rusqlite::params![identity.family, identity.machine, identity.value],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let mut verified_planning_witness = false;
        for (record_id, owner_project, owner) in witnesses {
            if owner_project != project.0 || owner != task_id_str {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid(format!(
                        "shared {} identity {}/{} is retained for project {} task {}, requested project {} task {}; restore its original owner and re-export any distinct member from its source",
                        identity.family, identity.machine, identity.value,
                        owner_project, owner, project.0, task.id.0,
                    )));
            }
            let cache_key = (record_id, owner);
            if !cached_witnesses.contains_key(&cache_key) {
                let record_obj_id = ObjectId::from_stored(cache_key.0.clone())
                    .ok_or_else(|| super::invalid("invalid witness record id"))?;
                #[cfg(test)]
                IDENTITY_WITNESS_DECODES.with(|count| count.set(count.get().saturating_add(1)));
                let held = origin::canonical_witness_document(
                    connection,
                    &record_obj_id,
                    project,
                    task.id,
                )?
                .ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "historical witness member is missing from canonical record".into(),
                    )
                })?;
                let proj_bytes: Option<Vec<u8>> = doc_stmt
                    .query_row(
                        rusqlite::params![cache_key.0.as_str(), cache_key.1.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                let proj_doc = proj_bytes
                    .as_deref()
                    .and_then(|bytes| serde_json::from_slice::<TaskDocument>(bytes).ok());
                if proj_doc.as_ref() != Some(&held) {
                    return Err(StoreError::InvalidWorkProjection(
                        "work_task_sync_document_members projection differs from canonical record"
                            .into(),
                    ));
                }
                let notes = held
                    .notes
                    .into_iter()
                    .map(|note| (note.id.as_str().to_owned(), note))
                    .collect();
                cached_witnesses.insert(
                    cache_key.clone(),
                    CachedWitness {
                        notes,
                        activity: held.activity,
                    },
                );
            }
            let held = &cached_witnesses[&cache_key];
            if identity.family == "note" {
                let old = held.notes.get(&identity.value);
                let next = incoming_notes.get(identity.value.as_str()).copied();
                if old != next {
                    return Err(TaskSyncRefusal::DivergentPlanning
                        .invalid("shared_identity: known note content differs"));
                }
                if !verified_planning_witness {
                    verified_planning_witness = planning_feed_stmt.query_row(
                        rusqlite::params![project.0.as_str(), cache_key.0.as_str()],
                        |row| row.get::<_, bool>(0),
                    )?;
                }
            } else {
                let id = ObjectId::from_stored(identity.value.clone())
                    .ok_or_else(|| super::invalid("invalid activity identity"))?;
                let old = held
                    .activity
                    .get(&identity.machine)
                    .and_then(|entries| entries.get(&id));
                let next = task
                    .activity
                    .get(&identity.machine)
                    .and_then(|entries| entries.get(&id));
                if let (Some(old), Some(next)) = (old, next) {
                    // Historical prepared/source documents are not current
                    // application authority. They still bind identity, and an
                    // equal revision must have one payload.
                    if old.state_revision <= next.state_revision {
                        crate::task_sync::shared::advance(old, next).map_err(refusal)?;
                    } else {
                        crate::task_sync::shared::advance(next, old).map_err(refusal)?;
                    }
                }
            }
        }
        if identity.family == "note" {
            let durable_owners = admitted_note_stmt
                .query_map(rusqlite::params![identity.value.as_str()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            if verified_planning_witness
                && !durable_owners
                    .iter()
                    .any(|(p, w, _, _)| p == &project.0 && w == &task_id_str)
            {
                return Err(super::invalid(
                    "admitted note table is missing an admitted shared note",
                ));
            }
            for (owner_project, owner_work_str, record_id, entry_kind) in durable_owners {
                if entry_kind.as_deref() != Some(super::folder::IMPORT_PLANNING_KIND) {
                    return Err(super::invalid(
                        "admitted note record disagrees with project feed",
                    ));
                }
                let owner_work = uuid::Uuid::parse_str(&owner_work_str)
                    .ok()
                    .filter(|uuid| uuid.to_string() == owner_work_str)
                    .map(crate::WorkId)
                    .ok_or_else(|| super::invalid("admitted note owner work_id is invalid"))?;
                let next = incoming_notes.get(identity.value.as_str()).copied();
                let cache_key = (record_id.clone(), owner_work_str.clone());
                if owner_project == project.0
                    && owner_work_str == task_id_str
                    && let Some(held) = cached_witnesses.get(&cache_key)
                {
                    if held.notes.get(&identity.value) != next {
                        return Err(TaskSyncRefusal::DivergentPlanning
                            .invalid("shared_identity: known note content differs"));
                    }
                    continue;
                }
                let record_cache_key = (owner_project.clone(), record_id.clone());
                if !cached_admitted_records.contains_key(&record_cache_key) {
                    let record_obj_id = ObjectId::from_stored(record_id.clone())
                        .ok_or_else(|| super::invalid("shared note anchor identity is invalid"))?;
                    let owner_project_id = crate::ProjectId(owner_project.clone());
                    let planning = origin::planning_record_cached_or_direct(
                        connection,
                        &record_obj_id,
                        &owner_project_id,
                    )?;
                    cached_admitted_records.insert(record_cache_key.clone(), planning);
                }
                let note_obj_id = ObjectId::from_stored(identity.value.clone())
                    .ok_or_else(|| super::invalid("invalid note identity"))?;
                let planning = &cached_admitted_records[&record_cache_key];
                let old = planning
                    .notes
                    .get(&(owner_work, note_obj_id))
                    .and_then(|&index| {
                        planning
                            .record
                            .changes
                            .get(&owner_work)
                            .and_then(|doc| doc.as_ref())
                            .and_then(|doc| doc.notes.get(index))
                    })
                    .ok_or_else(|| {
                        super::invalid("admitted note record differs from canonical planning")
                    })?;
                if owner_project != project.0 || owner_work_str != task_id_str {
                    return Err(TaskSyncRefusal::IdCollision.invalid(format!(
                        "shared {} identity {}/{} is retained for project {} task {}, requested project {} task {}; restore its original owner and re-export any distinct member from its source",
                        identity.family,
                        identity.machine,
                        identity.value,
                        owner_project,
                        owner_work_str,
                        project.0,
                        task.id.0,
                    )));
                }
                if Some(old) != next {
                    return Err(TaskSyncRefusal::DivergentPlanning
                        .invalid("shared_identity: known note content differs"));
                }
            }
        }
    }
    Ok(())
}

fn validate_native_echoes(
    connection: &Connection,
    item: &WorkItem,
    incoming: &TaskDocument,
    witnessed: &mut super::evidence::WitnessedStarts,
) -> Result<(), StoreError> {
    if !incoming.activity.is_empty() {
        let events = super::query::canonical_work_event_records_for_item(connection, item.work_id)?;
        let known = retained_for_capture(connection, item)?;
        let (local_episodes, historical_notices) =
            super::activity::native_with_history(item, &events, "")?;
        let mut known_alias_by_id = std::collections::HashMap::<&ObjectId, &str>::new();
        if let Some(known) = &known {
            for (alias, entries) in &known.activity {
                for id in entries.keys() {
                    known_alias_by_id.entry(id).or_insert(alias.as_str());
                }
            }
        }
        for (machine, entries) in &incoming.activity {
            for (id, notice) in entries {
                if let Some(base) = local_episodes.get(id) {
                    let mut actual = base.clone();
                    actual.origin_machine.clone_from(machine);
                    if known_alias_by_id
                        .get(id)
                        .is_some_and(|&alias| alias != machine.as_str())
                    {
                        return Err(TaskSyncRefusal::DivergentPlanning.invalid(
                            "shared_identity: incoming native episode changes its origin-machine alias",
                        ));
                    }
                    if &actual != notice {
                        let historical = historical_notices
                            .get(&(id.clone(), notice.event_id.clone()))
                            .map(|base_hist| {
                                let mut stamped = base_hist.clone();
                                stamped.origin_machine.clone_from(machine);
                                stamped
                            });
                        if historical.as_ref() != Some(notice)
                            || crate::task_sync::shared::advance(notice, &actual).is_err()
                        {
                            return Err(TaskSyncRefusal::DivergentPlanning.invalid(format!(
                                "activity_conflict: incoming episode {id} revision {} does not match a canonical prefix of local revision {}; export with the original alias {machine}, merge the local notice, and retry the resolved folder",
                                notice.state_revision, actual.state_revision,
                            )));
                        }
                    }
                } else {
                    if foreign_original(connection, item, id)? {
                        let kind: String = connection.query_row(
                            "SELECT object_kind FROM objects WHERE object_id=?1",
                            [id.as_str()],
                            |row| row.get(0),
                        )?;
                        if kind != "work_event" {
                            return Err(TaskSyncRefusal::IdCollision
                                .invalid("activity start names a different foreign object"));
                        }
                        let event: crate::WorkEvent = super::evidence::shared_original_on(
                            connection,
                            &item.project_id,
                            id,
                            "work_event",
                        )?
                        .decode()?;
                        if event.project_id != item.project_id || event.work_id != item.work_id {
                            return Err(TaskSyncRefusal::IdCollision
                                .invalid("activity start names a foreign event for another task"));
                        }
                        let start = if super::activity::successor_action(&event.transition) {
                            witnessed
                                .contains(connection, id, &event)?
                                .then(|| super::activity::started_notice(id, &event, machine))
                        } else {
                            super::activity::native(item, &[(id.clone(), event)], machine)?
                                .remove(id)
                        };
                        let start = start.ok_or_else(|| {
                            TaskSyncRefusal::IdCollision.invalid(
                                "activity id names a foreign event that did not start its episode",
                            )
                        })?;
                        crate::task_sync::shared::advance(&start, notice).map_err(refusal)?;
                        continue;
                    }
                    let held: bool = connection.query_row(
                        "SELECT EXISTS(SELECT 1 FROM objects WHERE object_id=?1)",
                        [id.as_str()],
                        |row| row.get(0),
                    )?;
                    if held {
                        return Err(TaskSyncRefusal::IdCollision
                            .invalid("activity start names a different native object"));
                    }
                }
            }
        }
    }
    for note in &incoming.notes {
        super::notes::validate_native_echo(connection, item, note)?;
    }
    Ok(())
}

/// Foreign canonical originals corroborate asserted provenance, never local
/// runtime state. Their admission still binds this exact project.
pub(super) fn foreign_original(
    connection: &Connection,
    item: &WorkItem,
    id: &ObjectId,
) -> Result<bool, StoreError> {
    let project: Option<String> = connection.query_row(
        "SELECT pack.project_id FROM work_task_sync_evidence_imported original
         JOIN work_task_sync_evidence_packs pack ON pack.admission_id=original.admission_id WHERE original.object_id=?1",
        [id.as_str()], |row| row.get(0)).optional()?;
    if project
        .as_ref()
        .is_some_and(|project| project != &item.project_id.0)
    {
        return Err(TaskSyncRefusal::IdCollision
            .invalid("shared identity names a foreign original from another project"));
    }
    Ok(project.is_some())
}

/// Notes known from this item's prior admitted `task_sync_import_planning`
/// document (O(1) lookup via baseline / last-noted / last-admitted record).
/// Excludes notes that exist only in an initial snapshot origin or an
/// un-admitted publication witness.
fn admitted_prior_note_ids(
    connection: &Connection,
    item: &WorkItem,
) -> Result<std::collections::HashSet<ObjectId>, StoreError> {
    let entry =
        baseline::entries(connection, &item.project_id, [item.work_id])?.remove(&item.work_id);
    let next = if entry.as_ref().is_some_and(|entry| entry.document.is_none()) {
        last_admitted_document(connection, item)?
            .map(|(doc, include_notes, _)| (doc, include_notes))
    } else {
        match entry {
            Some(entry) => {
                let durable: Option<(String, i64)> = connection
                    .prepare_cached(
                        "SELECT record_id, include_notes
                         FROM work_task_sync_planning_members
                         WHERE project_id = ?1
                           AND work_id = ?2
                           AND position = ?3",
                    )?
                    .query_row(
                        rusqlite::params![
                            item.project_id.0,
                            item.work_id.0.to_string(),
                            entry.position
                        ],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?;
                let Some((_, include_notes)) =
                    durable.filter(|(rec, _)| rec == entry.record.as_str())
                else {
                    return Err(super::invalid(
                        "retained shared task baseline disagrees with durable planning membership",
                    ));
                };
                entry
                    .document
                    .map(|document| (document, include_notes != 0))
            }
            None => None,
        }
    };
    let Some((doc, include_notes)) = next else {
        return Ok(std::collections::HashSet::new());
    };
    let notes_source = if include_notes {
        Some(doc)
    } else {
        last_noted_document(connection, item)?
    };
    Ok(notes_source.map_or_default(|doc| doc.notes.into_iter().map(|note| note.id).collect()))
}

pub(in crate::storage::work) fn validate_update(
    connection: &Connection,
    item: &WorkItem,
    incoming: &TaskDocument,
    witnessed: &mut super::evidence::WitnessedStarts,
) -> Result<(), StoreError> {
    if let Some(mut before) = retained_for_capture(connection, item)? {
        // The incoming folder is the resolved text. Preserve identity checks
        // for members it carries while accepting explicit removals, and require
        // a verified durable anchor in `work_task_sync_admitted_notes` for
        // every withdrawn note known from a prior admitted planning document.
        // Notes present only in an origin snapshot or publication-only witness
        // legitimately return `Ok(false)` while still failing closed on any
        // contradictory durable anchor.
        let admitted_prior = admitted_prior_note_ids(connection, item)?;
        let incoming_note_ids: std::collections::HashSet<&ObjectId> =
            incoming.notes.iter().map(|next| &next.id).collect();
        for note in &before.notes {
            if !incoming_note_ids.contains(&note.id) {
                let admitted =
                    note_was_admitted_on(connection, &item.project_id, item.work_id, &note.id)?;
                if admitted_prior.contains(&note.id) && !admitted {
                    return Err(super::invalid(
                        "admitted note table is missing an admitted shared note",
                    ));
                }
            }
        }
        before
            .notes
            .retain(|note| incoming_note_ids.contains(&note.id));
        crate::task_sync::shared::retains(&before, incoming).map_err(refusal)?;
    }
    validate_identities(connection, incoming, &item.project_id)?;
    validate_native_echoes(connection, item, incoming, witnessed)
}

pub(in crate::storage) struct NoteMember {
    pub record: ObjectId,
    pub index: usize,
    pub position: i64,
    pub note: SharedNote,
}

struct AdditionalNoteRow {
    note_id: String,
    record_str: String,
    admitted_index: i64,
    admitted_json: Vec<u8>,
    position: Option<i64>,
    entry_kind: Option<String>,
    first_record: Option<String>,
    first_pos: Option<i64>,
    first_index: Option<i64>,
    first_json: Option<Vec<u8>>,
}

/// Only late admitted notes need virtual rows. Initial origin members already
/// have inherited locators, and native echoes already have canonical rows.
/// Anchor each row at its first admitted planning record, never a prepared or
/// source-only copy. This reader does not participate in note-index derivation.
pub(in crate::storage) fn additional_notes(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Vec<NoteMember>, StoreError> {
    super::query::on_one_snapshot(connection, |connection| {
        super::with_origin_scope(connection, || {
            #[cfg(test)]
            NOTE_ENUMERATIONS.with(|count| count.set(count.get() + 1));
            let origin = origin::for_item(connection, item)?;
            let origin_note_ids: std::collections::HashSet<ObjectId> =
                origin.as_ref().map_or_default(|origin| {
                    origin
                        .task
                        .notes
                        .iter()
                        .map(|note| note.id.clone())
                        .collect()
                });
            let mut output = Vec::new();
            let work_id_str = item.work_id.0.to_string();
            // Enumerate durable first admissions directly (O(#distinct notes),
            // independent of scalar planning-edit history) and cross-check the
            // rebuildable first-admission projection against the durable row's
            // exact `(record_id, note_index, note_json)` so healthy reads decode
            // only one `SharedNote` per distinct note (O(N) linear, never
            // quadratic full-document decodes) while failing closed on tampering
            // of either table.
            let candidates = connection
                .prepare_cached(
                    "SELECT admitted.note_id, admitted.record_id, admitted.note_index, admitted.note_json,
                            entry.position, entry.object_kind,
                            first.record_id, first.position, first.note_index, first.note_json
                     FROM work_task_sync_admitted_notes AS admitted
                     LEFT JOIN work_feed_entries AS entry
                       ON entry.feed_kind = 'project'
                      AND entry.feed_id = admitted.project_id
                      AND entry.object_id = admitted.record_id
                     LEFT JOIN work_task_sync_note_first_admissions AS first
                       ON first.project_id = admitted.project_id
                      AND first.work_id = admitted.work_id
                      AND first.note_id = admitted.note_id
                     WHERE admitted.project_id = ?1
                       AND admitted.work_id = ?2
                     ORDER BY entry.position, admitted.note_id",
                )?
                .query_map(rusqlite::params![item.project_id.0, work_id_str], |row| {
                    Ok(AdditionalNoteRow {
                        note_id: row.get(0)?,
                        record_str: row.get(1)?,
                        admitted_index: row.get(2)?,
                        admitted_json: row.get(3)?,
                        position: row.get(4)?,
                        entry_kind: row.get(5)?,
                        first_record: row.get(6)?,
                        first_pos: row.get(7)?,
                        first_index: row.get(8)?,
                        first_json: row.get(9)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut durable_note_ids = std::collections::HashSet::with_capacity(candidates.len());
            for AdditionalNoteRow {
                note_id,
                record_str,
                admitted_index,
                admitted_json,
                position,
                entry_kind,
                first_record,
                first_pos,
                first_index,
                first_json,
            } in candidates
            {
                let (Some(position), Some(kind)) = (position, entry_kind) else {
                    return Err(super::invalid(
                        "admitted note record disagrees with project feed",
                    ));
                };
                if kind != super::folder::IMPORT_PLANNING_KIND {
                    return Err(super::invalid(
                        "admitted note record disagrees with project feed",
                    ));
                }
                let note_id = ObjectId::from_stored(note_id)
                    .ok_or_else(|| super::invalid("shared note identity is invalid"))?;
                durable_note_ids.insert(note_id.clone());
                let durable_note: SharedNote = serde_json::from_slice(&admitted_json)?;
                if let Some(first_record) = &first_record {
                    if first_record != &record_str || first_pos != Some(position) {
                        return Err(super::invalid(
                            "admitted note anchor disagrees with first admission",
                        ));
                    }
                    let first_note = first_json
                        .as_deref()
                        .map(serde_json::from_slice::<SharedNote>)
                        .transpose()?;
                    if first_index != Some(admitted_index)
                        || first_note.as_ref() != Some(&durable_note)
                    {
                        return Err(super::invalid(
                            "admitted note first-admission projection disagrees with durable admission",
                        ));
                    }
                }
                if origin_note_ids.contains(&note_id) {
                    continue;
                }
                let native: bool = connection.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM ({}) notes WHERE notes.hash=?2)",
                        super::super::notes::NOTE_OBJECTS
                    ),
                    rusqlite::params![work_id_str, note_id.as_str()],
                    |row| row.get(0),
                )?;
                if native {
                    continue;
                }
                let record = ObjectId::from_stored(record_str)
                    .ok_or_else(|| super::invalid("shared note anchor identity is invalid"))?;
                if first_record.is_some() {
                    let index = usize::try_from(admitted_index).map_err(|_| {
                        super::invalid("admitted note first-admission index is negative")
                    })?;
                    if durable_note.id != note_id {
                        return Err(super::invalid(
                            "admitted note first-admission projection differs from note identity",
                        ));
                    }
                    output.push(NoteMember {
                        record,
                        index: index + 1,
                        position,
                        note: durable_note,
                    });
                    continue;
                }
                if has_earlier_note_planning_witness(
                    connection,
                    &item.project_id,
                    &work_id_str,
                    &note_id,
                    position,
                )? {
                    return Err(super::invalid(
                        "admitted note anchor disagrees with first admission",
                    ));
                }
                let durable_member: Option<(String, Option<Vec<u8>>)> = connection
                    .prepare_cached(
                        "SELECT record_id, document_json
                         FROM work_task_sync_planning_members
                         WHERE project_id = ?1
                           AND work_id = ?2
                           AND position = ?3",
                    )?
                    .query_row(
                        rusqlite::params![item.project_id.0, &work_id_str, position],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
                    )
                    .optional()?;
                let Some((member_rec, Some(doc_bytes))) = durable_member else {
                    return Err(super::invalid("shared note anchor has no task document"));
                };
                if member_rec != record.as_str() {
                    return Err(super::invalid(
                        "admitted note record differs from canonical planning",
                    ));
                }
                let document: TaskDocument = serde_json::from_slice(&doc_bytes)?;
                let (index, note) = document
                    .notes
                    .into_iter()
                    .enumerate()
                    .find(|(_, candidate)| candidate.id == note_id)
                    .ok_or_else(|| super::invalid("shared note anchor member is missing"))?;
                if i64::try_from(index).ok() != Some(admitted_index) || durable_note != note {
                    return Err(super::invalid(
                        "admitted note record differs from canonical planning",
                    ));
                }
                output.push(NoteMember {
                    record,
                    index: index + 1,
                    position,
                    note,
                });
            }
            // Bounded O(#distinct notes) integrity checks against the current
            // admitted planning document and withdrawn-note projection; full
            // historical reconciliation across all planning records runs in doctor.
            for note_id in admitted_prior_note_ids(connection, item)? {
                if !durable_note_ids.contains(&note_id) {
                    return Err(super::invalid(
                        "admitted note table is missing an admitted shared note",
                    ));
                }
            }
            let missing_withdrawn_durable: bool = connection
                .prepare_cached(
                    "SELECT EXISTS(
                         SELECT 1
                         FROM work_task_sync_withdrawn_notes AS withdrawn
                         LEFT JOIN work_task_sync_admitted_notes AS admitted
                           ON admitted.project_id = withdrawn.project_id
                          AND admitted.work_id = withdrawn.work_id
                          AND admitted.note_id = withdrawn.note_id
                         WHERE withdrawn.project_id = ?1
                           AND withdrawn.work_id = ?2
                           AND admitted.record_id IS NULL
                     )",
                )?
                .query_row(rusqlite::params![item.project_id.0, work_id_str], |row| {
                    row.get(0)
                })?;
            if missing_withdrawn_durable {
                return Err(super::invalid(
                    "admitted note table is missing an admitted shared note",
                ));
            }
            Ok(output)
        })
    })
}

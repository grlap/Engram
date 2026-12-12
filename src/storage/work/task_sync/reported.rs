//! Imported completion is an inert report, never a local successful run.
//! An imported cancellation or supersession is the ordinary disposal event.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, params};

use super::super::{WorkEventDraft, feeds, planning, query};
use crate::{
    ActorContext, CanonicalObject, RestoredRecord, RestoredRelationBasis, RootExecutionState,
    SqliteStore, StoreError, WorkEvent, WorkGraphSnapshotItem, WorkLifecycle, WorkRunState,
    WorkTransition, task_sync::TaskDocument,
};

pub(super) fn apply_on(
    transaction: &Transaction<'_>,
    task: &TaskDocument,
    mut snapshot: WorkGraphSnapshotItem,
    actor: &ActorContext,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut item = query::load_work_item(transaction, task.id)?;
    if !matches!(
        item.lifecycle,
        WorkLifecycle::Open | WorkLifecycle::Proposed
    ) || super::folder_admission::engaged_run(transaction, task.id, now)?.is_some()
        || super::super::completion::live_descendant_execution_authority(transaction, task.id, now)?
        || task.lifecycle != WorkLifecycle::Completed
        || task.completion.is_none()
    {
        return Err(invalid("reported completion lost admission"));
    }
    let Ended {
        run,
        claim,
        execution,
        released: _,
    } = end_dormant_execution(transaction, &item, actor, now)?;
    snapshot.origin = item.origin;
    snapshot
        .source_snapshot_id
        .clone_from(&item.source_snapshot_id);
    let durable_bounds = query::durable_episode_bounds(transaction, task.id)?;
    let latest_projected = query::latest_restored_record(transaction, task.id)?;
    let projected_head = latest_projected
        .as_ref()
        .map(|(id, previous)| {
            i64::try_from(previous.generation_index)
                .map(|g| (g, id))
                .map_err(|_| invalid("reported generation exceeds storage bound"))
        })
        .transpose()?;
    let durable_head = durable_bounds
        .as_ref()
        .and_then(query::DurableEpisodeBounds::latest_restored_head);
    if durable_head != projected_head {
        return Err(invalid(
            "restored record projection disagrees with durable restored head",
        ));
    }
    let generation_index = match durable_head {
        None => 0,
        Some((gen_i64, _)) => usize::try_from(gen_i64)
            .ok()
            .and_then(|g| g.checked_add(1))
            .ok_or_else(|| invalid("reported generation exceeds storage bound"))?,
    };
    // Shared notes retain their original native/import identities. A completion
    // report adds only the outcome, without inheriting those notes a second time.
    let mut history = super::history(task, actor, now);
    history.notes.clear();
    history.events.clear();
    #[cfg(test)]
    let restored_decodes_before = query::RESTORED_RECORD_DECODES.with(std::cell::Cell::get);
    if let Some(completion) = history.completion.as_mut()
        && let Some(episode_id) =
            super::shared::next_reported_completion_episode_id(transaction, task.id)?
    {
        completion.completion_episode = Some(episode_id);
    }
    #[cfg(test)]
    {
        let after = query::RESTORED_RECORD_DECODES.with(std::cell::Cell::get);
        REPORT_APPLY_RESTORED_DECODES.with(|count| {
            count.set(
                count
                    .get()
                    .saturating_add(after.saturating_sub(restored_decodes_before)),
            );
        });
    }
    let record = RestoredRecord {
        schema_version: crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
        project_id: item.project_id.clone(),
        work_id: task.id,
        generation_index,
        item: snapshot,
        relations: RestoredRelationBasis {
            prerequisites: task.prerequisites.clone(),
            blockers: task.snapshot_blockers(),
        },
        history,
    };
    let prev_stats = durable_bounds
        .and_then(|bounds| bounds.restored)
        .unwrap_or_else(query::RestoredEpisodeStats::initial);
    let stats = query::next_restored_episode_stats(prev_stats, &record);
    let object = CanonicalObject::mint(&record)?;
    SqliteStore::insert_object(transaction, "work_restored_record", &object)?;
    let (disposal_lifecycle, disposal_superseded_by, disposal_reason) =
        super::shared_disposal::restored_disposal_summary(&record);
    transaction.execute(
        "INSERT INTO work_restored_records(work_id, generation_index, record_id, max_explicit_episode, untagged_episode_slots, note_count, disposal_lifecycle, disposal_superseded_by, disposal_reason) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            task.id.0.to_string(),
            i64::try_from(generation_index)
                .map_err(|_| invalid("reported generation exceeds storage bound"))?,
            object.key().as_str(),
            stats.max_explicit_episode,
            stats.untagged_episode_slots,
            i64::try_from(record.history.notes.len())
                .map_err(|_| invalid("reported note count exceeds storage bound"))?,
            disposal_lifecycle,
            disposal_superseded_by,
            disposal_reason,
        ],
    )?;
    query::upsert_durable_restored_episode_bounds(
        transaction,
        task.id,
        generation_index,
        object.key(),
        stats,
        record.history.notes.len(),
        0,
    )?;
    item.lifecycle = WorkLifecycle::Completed;
    item.active_run_id = None;
    item.restored = true;
    item.revision += 1;
    item.updated_at = now;
    planning::persist_work_item(transaction, &item)?;
    feeds::append_work_event(
        transaction,
        &WorkEventDraft {
            schema_version: crate::schema::SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: run.as_ref().map(|run| run.run_id),
            revision: item.revision,
            work: item,
            run,
            root_execution: execution,
            claim,
            handoff_offer: None,
            blocker: None,
            transition: WorkTransition::CompletionReported {
                record: object.key().clone(),
            },
            actor: actor.clone(),
            created_at: now,
        },
    )?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(super) static REFRESHED_WORKS: std::cell::RefCell<Vec<crate::WorkId>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(super) static REFRESH_FULL_EVENT_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(super) static REPORT_APPLY_RESTORED_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Add an inert current proof for an edited restored completion.
pub(super) fn refresh_restored_completion_on(
    transaction: &Transaction<'_>,
    task: &TaskDocument,
    actor: &ActorContext,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    #[cfg(test)]
    struct RefreshScanGuard(usize);
    #[cfg(test)]
    impl Drop for RefreshScanGuard {
        fn drop(&mut self) {
            let after = query::CANONICAL_EVENT_HISTORY_READS.with(std::cell::Cell::get);
            REFRESH_FULL_EVENT_SCANS.with(|count| {
                count.set(count.get().saturating_add(after.saturating_sub(self.0)));
            });
        }
    }
    #[cfg(test)]
    let _refresh_scan_guard =
        RefreshScanGuard(query::CANONICAL_EVENT_HISTORY_READS.with(std::cell::Cell::get));
    #[cfg(test)]
    REFRESHED_WORKS.with(|works| works.borrow_mut().push(task.id));
    let item = query::load_work_item(transaction, task.id)?;
    if !item.restored
        || item.lifecycle != WorkLifecycle::Completed
        || task.lifecycle != WorkLifecycle::Completed
    {
        return Ok(());
    }
    let has_events =
        query::latest_canonical_work_event_for_item_optional(transaction, task.id)?.is_some();
    if has_events && !query::work_completed_by_restored_record_on(transaction, &item)? {
        return Ok(());
    }
    let durable_bounds = query::durable_episode_bounds(transaction, task.id)?;
    let durable_head = durable_bounds
        .as_ref()
        .and_then(query::DurableEpisodeBounds::latest_restored_head);
    let Some((previous_id, mut record)) = query::latest_restored_record(transaction, task.id)?
    else {
        if durable_head.is_some() {
            return Err(invalid(
                "restored record projection disagrees with durable restored head",
            ));
        }
        return Ok(());
    };
    let projected_gen = i64::try_from(record.generation_index)
        .map_err(|_| invalid("reported generation exceeds storage bound"))?;
    if durable_head != Some((projected_gen, &previous_id)) {
        return Err(invalid(
            "restored record projection disagrees with durable restored head",
        ));
    }
    let Some(previous) = &record.history.completion else {
        return Ok(());
    };
    let Some(current) = &task.completion else {
        return Ok(());
    };
    if previous.completed_at != current.completed_at
        || crate::task_sync::SharedActor::from_actor(&previous.actor) != current.actor
        || previous.summary == current.summary
    {
        return Ok(());
    }
    let previous_episode = previous.completion_episode;
    record.generation_index = record
        .generation_index
        .checked_add(1)
        .ok_or_else(|| invalid("reported generation exceeds storage bound"))?;
    record.history = super::history(task, actor, now);
    record.history.notes.clear();
    record.history.events.clear();
    if let Some(completion) = record.history.completion.as_mut() {
        completion.shared_text_revision = true;
        completion.completion_episode = previous_episode;
    }
    let planning = super::baseline::entries(transaction, &item.project_id, [task.id])?
        .remove(&task.id)
        .ok_or_else(|| invalid("corrected completion has no admitted planning record"))?;
    record.history.events.push(crate::WorkGraphSnapshotEvent {
        kind: "shared_completion_proof".into(),
        work_revision: item.revision,
        occurred_at: now,
        reason: Some(format!(
            "{} {}",
            previous_id.as_str(),
            planning.record.as_str()
        )),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor.clone(),
        completion_checkpoint: false,
        completion_episode: None,
    });
    let prev_stats = durable_bounds
        .and_then(|bounds| bounds.restored)
        .unwrap_or_else(query::RestoredEpisodeStats::initial);
    let stats = query::next_restored_episode_stats(prev_stats, &record);
    let object = CanonicalObject::mint(&record)?;
    SqliteStore::insert_object(transaction, "work_restored_record", &object)?;
    let (disposal_lifecycle, disposal_superseded_by, disposal_reason) =
        super::shared_disposal::restored_disposal_summary(&record);
    transaction.execute(
        "INSERT INTO work_restored_records(work_id,generation_index,record_id,max_explicit_episode,untagged_episode_slots,note_count,disposal_lifecycle,disposal_superseded_by,disposal_reason) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            task.id.0.to_string(),
            i64::try_from(record.generation_index)
                .map_err(|_| invalid("reported generation exceeds storage bound"))?,
            object.key().as_str(),
            stats.max_explicit_episode,
            stats.untagged_episode_slots,
            i64::try_from(record.history.notes.len())
                .map_err(|_| invalid("reported note count exceeds storage bound"))?,
            disposal_lifecycle,
            disposal_superseded_by,
            disposal_reason,
        ],
    )?;
    query::upsert_durable_restored_episode_bounds(
        transaction,
        task.id,
        record.generation_index,
        object.key(),
        stats,
        record.history.notes.len(),
        0,
    )?;
    super::super::note_index::append_inherited(transaction, object.key(), &record)?;
    Ok(())
}

/// A linked local proof is history, never the initial relation replay basis.
pub(in crate::storage::work) fn is_linked_correction_proof(
    connection: &Connection,
    record: &RestoredRecord,
) -> Result<bool, StoreError> {
    Ok(linked_correction_proof_planning_id(connection, record)?.is_some())
}

/// SQL probe used by `linked_correction_proof_planning_id` to recognize a
/// locally written `shared_completion_proof` from independent local evidence
/// while keeping inert foreign proof lookups O(1) via
/// `work_task_sync_planning_members_record`.
pub(in crate::storage) const LINKED_CORRECTION_PROOF_PLANNING_SQL: &str = "SELECT
     EXISTS(SELECT 1 FROM work_feed_entries WHERE feed_kind='project' AND feed_id=?1 AND object_kind=?2 AND object_id=?3)
     OR EXISTS(SELECT 1 FROM objects WHERE object_id=?3 AND object_kind=?2)
     OR EXISTS(SELECT 1 FROM work_task_sync_planning_members INDEXED BY work_task_sync_planning_members_record WHERE project_id=?1 AND work_id=?4 AND record_id=?3)
     OR EXISTS(SELECT 1 FROM work_task_sync_document_members WHERE record_id=?3 AND work_id=?4 AND project_id=?1)";

/// Returns the local admitted planning record id when `record` is a locally
/// linked `shared_completion_proof` written in this store, or `None` for
/// ordinary restored records and inert foreign proofs received in snapshots.
///
/// Uses durable `work_completion_episode_bounds.inherited_restored_count` so
/// locally appended proofs (`generation_index >= inherited_restored_count`)
/// fail closed even if their planning id is rewritten to a valid nonexistent
/// id, while genuine inherited snapshot proofs stay O(1) via independent local
/// evidence (`work_feed_entries`, `objects`, `work_task_sync_planning_members`,
/// or `work_task_sync_document_members`).
pub(in crate::storage::work) fn linked_correction_proof_planning_id(
    connection: &Connection,
    record: &RestoredRecord,
) -> Result<Option<crate::ObjectId>, StoreError> {
    let has_proof_marker = record
        .history
        .events
        .iter()
        .any(|event| event.kind == "shared_completion_proof");
    let is_shared_revision = record
        .history
        .completion
        .as_ref()
        .is_some_and(|completion| completion.shared_text_revision);
    if !has_proof_marker && !is_shared_revision {
        return Ok(None);
    }
    let is_locally_appended = match query::durable_episode_bounds(connection, record.work_id)? {
        Some(bounds) if bounds.has_restored => i64::try_from(record.generation_index)
            .is_ok_and(|generation| generation >= bounds.inherited_restored_count),
        _ => {
            let has_restored_rows: bool = connection
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM work_restored_records WHERE work_id = ?1)",
                )?
                .query_row([record.work_id.0.to_string()], |row| row.get(0))?;
            if has_restored_rows {
                return Err(StoreError::InvalidWorkProjection(
                    "durable completion episode bounds missing for restored record".into(),
                ));
            }
            false
        }
    };
    if !has_proof_marker {
        if is_locally_appended {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion revision is missing its predecessor proof"
                    .into(),
            ));
        }
        return Ok(None);
    }
    let [marker] = record.history.events.as_slice() else {
        if is_locally_appended {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion proof carries extra events".into(),
            ));
        }
        return Ok(None);
    };
    let Some((previous, planning)) = marker
        .reason
        .as_deref()
        .and_then(|reason| reason.split_once(' '))
    else {
        if is_locally_appended {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion proof has malformed link reason".into(),
            ));
        }
        return Ok(None);
    };
    let (Some(previous), Some(planning)) = (
        crate::ObjectId::from_stored(previous.to_owned()),
        crate::ObjectId::from_stored(planning.to_owned()),
    ) else {
        if is_locally_appended {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion proof has invalid link ids".into(),
            ));
        }
        return Ok(None);
    };
    let local_evidence_exists: bool = connection
        .prepare_cached(LINKED_CORRECTION_PROOF_PLANNING_SQL)?
        .query_row(
            params![
                record.project_id.0,
                super::folder::IMPORT_PLANNING_KIND,
                planning.as_str(),
                record.work_id.0.to_string(),
            ],
            |row| row.get(0),
        )?;
    if !local_evidence_exists {
        if is_locally_appended {
            return Err(StoreError::InvalidWorkProjection(
                "locally appended shared completion proof is missing local planning evidence"
                    .into(),
            ));
        }
        return Ok(None);
    }
    let plan =
        super::origin::planning_record_cached_or_direct(connection, &planning, &record.project_id)?;
    let Some(before): Option<RestoredRecord> =
        SqliteStore::get_canonical_object_on(connection, &previous, "work_restored_record")?
            .map(|object| object.decode())
            .transpose()?
    else {
        return Err(StoreError::InvalidWorkProjection(
            "locally linked shared completion proof is missing its predecessor record".into(),
        ));
    };
    let Some(expected_prev_gen) = record
        .generation_index
        .checked_sub(1)
        .and_then(|gen_idx| i64::try_from(gen_idx).ok())
    else {
        return Err(StoreError::InvalidWorkProjection(
            "locally linked shared completion proof has invalid predecessor generation".into(),
        ));
    };
    let predecessor_projected: bool = connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_restored_records
                 WHERE work_id = ?1
                   AND generation_index = ?2
                   AND record_id = ?3
             )",
        )?
        .query_row(
            params![
                record.work_id.0.to_string(),
                expected_prev_gen,
                previous.as_str(),
            ],
            |row| row.get(0),
        )?;
    if !predecessor_projected {
        return Err(StoreError::InvalidWorkProjection(
            "locally linked shared completion proof is missing its projected predecessor record"
                .into(),
        ));
    }
    let (Some(old), Some(current), Some(admitted)) = (
        before.history.completion.as_ref(),
        record.history.completion.as_ref(),
        plan.record
            .changes
            .get(&record.work_id)
            .and_then(Option::as_ref)
            .and_then(|task| task.completion.as_ref()),
    ) else {
        return Err(StoreError::InvalidWorkProjection(
            "locally linked shared completion proof disagrees with local planning record".into(),
        ));
    };
    let matches = before.work_id == record.work_id
        && before.project_id == record.project_id
        && before.generation_index.checked_add(1) == Some(record.generation_index)
        && (!is_locally_appended || current.shared_text_revision)
        && old.completed_at == current.completed_at
        && crate::task_sync::SharedActor::from_actor(&old.actor)
            == crate::task_sync::SharedActor::from_actor(&current.actor)
        && admitted.completed_at == current.completed_at
        && admitted.actor == crate::task_sync::SharedActor::from_actor(&current.actor)
        && admitted.summary == current.summary;
    if !matches {
        return Err(StoreError::InvalidWorkProjection(
            "locally linked shared completion proof disagrees with local planning record".into(),
        ));
    }
    Ok(Some(planning))
}

/// A peer's cancellation or supersession of work this store holds Open,
/// recorded as the ordinary disposal event with the document's replacement
/// and reason. Like a reported completion it ends any dormant local run and
/// claim without crediting it, and fabricates no execution state.
pub(super) fn dispose_on(
    transaction: &Transaction<'_>,
    task: &TaskDocument,
    actor: &ActorContext,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut item = query::load_work_item(transaction, task.id)?;
    let open_descendants: i64 = transaction.query_row(
        "WITH RECURSIVE descendants(work_id) AS (
             SELECT work_id FROM work_items WHERE parent_id = ?1
             UNION
             SELECT child.work_id FROM work_items child
             JOIN descendants parent ON child.parent_id = parent.work_id
         )
         SELECT COUNT(*) FROM descendants
         JOIN work_items item USING(work_id)
         WHERE item.lifecycle IN ('proposed', 'open')",
        [item.work_id.0.to_string()],
        |row| row.get(0),
    )?;
    let reason = task.disposal_reason.clone();
    let lifecycle_matches = match task.lifecycle {
        WorkLifecycle::Cancelled => task.superseded_by.is_none(),
        WorkLifecycle::Superseded => task.superseded_by.is_some(),
        _ => false,
    };
    if item.lifecycle != WorkLifecycle::Open
        || open_descendants != 0
        || !lifecycle_matches
        || reason.is_none()
        || super::folder_admission::engaged_run(transaction, task.id, now)?.is_some()
        || super::super::completion::live_descendant_execution_authority(transaction, task.id, now)?
    {
        return Err(invalid("reported disposal lost admission"));
    }
    let reason = reason.unwrap_or_default();
    let Ended {
        run,
        claim,
        mut execution,
        released,
    } = end_dormant_execution(transaction, &item, actor, now)?;
    // As a local disposal does, account for a child's departed holder that
    // never contributed, so the root's own completion is not left waiting on
    // it. The waiver is attributed to the importing actor; it credits nothing.
    if item.work_id != item.root_id
        && let (Some(holder), Some(execution)) = (released.as_ref(), execution.as_mut())
        && planning::waive_root_contributor(execution, holder, &actor.actor_id, &reason)
    {
        execution.revision += 1;
        execution.updated_at = now;
        planning::persist_root_execution(transaction, execution)?;
    }
    item.lifecycle = task.lifecycle;
    item.superseded_by = task.superseded_by;
    item.active_run_id = None;
    item.revision += 1;
    item.updated_at = now;
    planning::persist_work_item(transaction, &item)?;
    feeds::append_work_event(
        transaction,
        &WorkEventDraft {
            schema_version: crate::schema::SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: run.as_ref().map(|run| run.run_id),
            revision: item.revision,
            work: item.clone(),
            run,
            root_execution: execution,
            claim,
            handoff_offer: None,
            blocker: None,
            transition: WorkTransition::Disposed {
                lifecycle: item.lifecycle,
                replacement_id: item.superseded_by,
                reason,
            },
            actor: actor.clone(),
            created_at: now,
        },
    )?;
    Ok(())
}

/// The runtime state a reported outcome ended, bound into its event.
struct Ended {
    run: Option<crate::WorkRun>,
    claim: Option<crate::WorkClaim>,
    execution: Option<crate::RootExecution>,
    /// The holder of a lapsed claim this outcome released.
    released: Option<crate::SessionId>,
}

/// Ends a dormant run and its expired claim for a reported outcome, and the
/// root's active execution when the task is that root. Admission already
/// excluded live execution on the task and its descendants.
fn end_dormant_execution(
    transaction: &Transaction<'_>,
    item: &crate::WorkItem,
    actor: &ActorContext,
    now: DateTime<Utc>,
) -> Result<Ended, StoreError> {
    let mut run = item
        .active_run_id
        .map(|id| query::load_work_run(transaction, id))
        .transpose()?;
    // As a local disposal does, a lapsed handoff offer on the run ends with
    // its audited expiry; admission already held a live one.
    if let Some(run) = &run {
        feeds::expire_handoff_offers(transaction, run.run_id, now, actor)?;
    }
    let mut claim = run
        .as_ref()
        .map(|run| query::load_work_claim_optional(transaction, run.run_id))
        .transpose()?
        .flatten();
    let mut released = None;
    if let Some(claim) = &mut claim
        && claim.state == crate::WorkClaimState::Active
    {
        released = Some(claim.holder.clone());
        claim.state = crate::WorkClaimState::Released;
        claim.revision += 1;
        claim.fence += 1;
        claim.expires_at = now;
        planning::persist_claim(transaction, claim)?;
    }
    // A restored root need never have had its own run: a child's local
    // execution can still have created the root aggregate that this report
    // must close and bind in its canonical event.
    let mut execution = if item.work_id == item.root_id {
        query::active_root_execution_optional(transaction, item.root_id)?
    } else {
        run.as_ref()
            .map(|run| query::load_root_execution(transaction, run.root_execution_id))
            .transpose()?
    };
    if let Some(run) = &mut run {
        let fence = if let Some(claim) = &claim {
            claim.fence
        } else {
            transaction.query_row(
                "SELECT claim_fence_head FROM work_runs WHERE run_id = ?1",
                [run.run_id.0.to_string()],
                |row| row.get::<_, i64>(0),
            )?
        };
        run.state = WorkRunState::Cancelled;
        run.executor = None;
        run.revision += 1;
        run.updated_at = now;
        planning::persist_work_run(transaction, run, fence)?;
    }
    // As for native root completion, end this iteration even if optional
    // descendants retain dormant runs. Admission already excluded live
    // descendant authority; those old runs must not keep the next iteration
    // on this generation's contributors, waivers and child seals.
    if let Some(execution) = &mut execution
        && item.work_id == item.root_id
        && execution.state == RootExecutionState::Active
    {
        execution.state = RootExecutionState::Cancelled;
        execution.revision += 1;
        execution.updated_at = now;
        planning::persist_root_execution(transaction, execution)?;
    }
    Ok(Ended {
        run,
        claim,
        execution,
        released,
    })
}

/// Check the exact report named by a native event, independently of current
/// projections and without treating an imported result as successful proof.
pub(in crate::storage) fn validate_on(
    connection: &Connection,
    event: &WorkEvent,
) -> Result<Option<RestoredRecord>, StoreError> {
    let WorkTransition::CompletionReported { record: id } = &event.transition else {
        return Ok(None);
    };
    let record: RestoredRecord =
        feeds::load_typed_work_object(connection, id, "work_restored_record")?;
    let mut basis = event.work.clone();
    basis.revision = 1;
    if record.schema_version != crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
        || record.work_id != event.work_id
        || record.project_id != event.project_id
        || record.history.completion.is_none()
        || !crate::graph_snapshot::restored_item_basis_matches(
            &record.item,
            &record.project_id,
            &basis,
        )
        || event.work.lifecycle != WorkLifecycle::Completed
        || event.work.active_run_id.is_some()
        || event.run.as_ref().is_some_and(|run| {
            run.state != WorkRunState::Cancelled
                || run.completion_seal.is_some()
                || run.executor.is_some()
        })
        || event
            .claim
            .as_ref()
            .is_some_and(|claim| claim.state == crate::WorkClaimState::Active)
    {
        return Err(invalid(
            "reported completion differs from its exact inert record",
        ));
    }
    let projected: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_restored_records WHERE work_id=?1
         AND generation_index=?2 AND record_id=?3)",
        params![
            event.work_id.0.to_string(),
            i64::try_from(record.generation_index)
                .map_err(|_| invalid("reported generation exceeds storage bound"))?,
            id.as_str()
        ],
        |row| row.get(0),
    )?;
    if !projected {
        return Err(invalid("reported completion record projection is missing"));
    }
    Ok(Some(record))
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidWorkProjection(message.into())
}

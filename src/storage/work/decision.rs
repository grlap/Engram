//! Portable planning decisions: explicit, shareable task-scoped planning
//! records that travel in task planning exchange even when broad work-note
//! export is off, without entering execution, gate, or acceptance-evidence
//! surfaces.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::super::{SqliteStore, StoreError};
use super::WorkNoteCapture;
use super::feeds::{
    inspect_work_request, load_typed_work_object, replay_operation, request_object,
};
use super::planning::{assert_actor_session, assert_revision, persist_operation_result};
use super::query::load_work_item;
use crate::domain::{
    MAX_WORK_NOTE_BYTES, ProjectId, RecordWorkPlanningDecisionRequest, SCHEMA_VERSION,
    WORK_PLANNING_DECISION_KIND, WorkId, WorkLifecycle, WorkPlanningDecision,
};
use crate::task_sync::{
    SharedActor,
    notes::{SharedDecision, author_exclusion, restricted},
    validate_shared_actor,
};
use crate::{CanonicalObject, ObjectId, memory::Redactor};

impl SqliteStore {
    pub(crate) fn record_work_planning_decision<R: Redactor>(
        &mut self,
        request: &RecordWorkPlanningDecisionRequest,
        redactor: &R,
    ) -> Result<WorkNoteCapture, StoreError> {
        inspect_work_request(redactor, request, &request.actor)?;
        assert_actor_session(&request.actor, &request.session_id)?;
        let body = validate_decision_body(&request.body)?;
        let shared_actor = SharedActor::from_actor(&request.actor);
        validate_shared_actor(&shared_actor)?;
        if let Some(reason) = author_exclusion(&shared_actor.actor_id)
            .or_else(|| author_exclusion(&shared_actor.actor_kind))
        {
            return Err(StoreError::InvalidWork(format!(
                "portable planning decision refused: {reason}"
            )));
        }
        let mut retry_request = request.clone();
        retry_request.expected_work_revision = 0;
        retry_request.recorded_at = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        retry_request.actor = request.actor.retry_stable();
        retry_request.body.clone_from(&body);
        let request_object = request_object(&retry_request)?;
        let transaction = self.begin_work_mutation()?;
        if let Some(capture) = replay_operation(
            &transaction,
            "record_work_planning_decision",
            &request.idempotency_key,
            request_object.key(),
        )? {
            transaction.commit()?;
            return Ok(capture);
        }
        let capture = append_decision_on(&transaction, request, body)?;
        persist_operation_result(
            &transaction,
            "record_work_planning_decision",
            &request.idempotency_key,
            request_object.key(),
            &capture,
        )?;
        transaction.commit()?;
        Ok(capture)
    }

    /// Test-only fast seeder for boundary budget tests: inserts canonical
    /// `WorkPlanningDecision` objects and feed entries in one transaction
    /// without repeating `enforce_task_file_decision_budget` on every setup row.
    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "test fixture helper forwards exact synthetic decision parameters"
    )]
    pub(in crate::storage::work) fn seed_native_decisions_for_budget_test(
        &mut self,
        project_id: &ProjectId,
        work_id: WorkId,
        count: usize,
        body_prefix: &str,
        fill_char: char,
        chunk_bytes: usize,
        actor: &crate::ActorContext,
        start_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<ObjectId>, StoreError> {
        let transaction = self.begin_work_mutation()?;
        let item = load_work_item(&transaction, work_id)?;
        let work_id_str = item.work_id.0.to_string();
        let mut sequence: i64 = transaction
            .query_row(
                "SELECT position FROM work_feed_heads WHERE feed_kind = ?1 AND feed_id = ?2",
                params![WORK_PLANNING_DECISION_KIND, &work_id_str],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let chunk: String = std::iter::repeat_n(fill_char, chunk_bytes).collect();
        let mut ids = Vec::with_capacity(count);
        for idx in 0..count {
            sequence += 1;
            let decision = WorkPlanningDecision {
                schema_version: SCHEMA_VERSION,
                project_id: project_id.clone(),
                root_id: item.root_id,
                work_id: item.work_id,
                sequence,
                body: format!("{body_prefix}_{idx}:{chunk}"),
                actor: actor.clone(),
                created_at: start_at + chrono::Duration::seconds(idx as i64),
            };
            validate_decision_shape(&decision)?;
            let object = CanonicalObject::mint(&decision)?;
            SqliteStore::insert_object(&transaction, WORK_PLANNING_DECISION_KIND, &object)?;
            append_decision_feed_entry(
                &transaction,
                PROJECT_PLANNING_DECISIONS_FEED_KIND,
                &decision.project_id.0,
                object.key(),
                &work_id_str,
            )?;
            let recorded_sequence = append_decision_feed_entry(
                &transaction,
                WORK_PLANNING_DECISION_KIND,
                &work_id_str,
                object.key(),
                &work_id_str,
            )?;
            debug_assert_eq!(recorded_sequence, sequence);
            ids.push(object.key().clone());
        }
        transaction.commit()?;
        Ok(ids)
    }

    pub(crate) fn lookup_planning_decision(
        &self,
        project_id: &ProjectId,
        work_id: WorkId,
        id: &ObjectId,
    ) -> Result<Option<(SharedDecision, crate::ActorContext)>, StoreError> {
        if let Some(native) = load_native_decision(&self.connection, project_id, work_id, id)? {
            let shared = SharedDecision {
                id: id.clone(),
                body: native.body,
                author: SharedActor::from_actor(&native.actor),
                recorded_at: native.created_at,
            };
            return Ok(Some((shared, native.actor)));
        }
        Ok(super::task_sync::shared::lookup_shared_decision(
            &self.connection,
            project_id,
            work_id,
            id,
        )?
        .map(|decision| {
            let actor = decision.author.reported();
            (decision, actor)
        }))
    }

    pub(crate) fn task_has_sync_baseline(
        &self,
        project_id: &ProjectId,
        work_id: WorkId,
    ) -> Result<bool, StoreError> {
        let work_id_str = work_id.0.to_string();
        Ok(self.connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_planning_members
                 WHERE project_id = ?1 AND work_id = ?2
             ) OR EXISTS(
                 SELECT 1 FROM work_task_sync_graph_nodes
                 WHERE view_kind = 'origin'
                   AND scope_id = ?1
                   AND work_id = ?2
             )",
            params![project_id.0, work_id_str],
            |row| row.get::<_, bool>(0),
        )?)
    }
}

pub(in crate::storage::work) const PROJECT_PLANNING_DECISIONS_FEED_KIND: &str =
    "project_planning_decisions";

fn append_decision_feed_entry(
    transaction: &Transaction<'_>,
    feed_kind: &str,
    feed_id: &str,
    object_id: &ObjectId,
    work_id: &str,
) -> Result<i64, StoreError> {
    let existing_position: Option<i64> = transaction
        .query_row(
            "SELECT position FROM work_feed_heads WHERE feed_kind = ?1 AND feed_id = ?2",
            params![feed_kind, feed_id],
            |row| row.get(0),
        )
        .optional()?;
    let position = existing_position
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| StoreError::InvalidWork("planning decision sequence overflow".into()))?;
    if existing_position.is_some() {
        transaction.execute(
            "UPDATE work_feed_heads SET position = ?3
             WHERE feed_kind = ?1 AND feed_id = ?2",
            params![feed_kind, feed_id, position],
        )?;
    } else {
        transaction.execute(
            "INSERT INTO work_feed_heads (feed_kind, feed_id, position)
             VALUES (?1, ?2, ?3)",
            params![feed_kind, feed_id, position],
        )?;
    }
    transaction.execute(
        "INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id, work_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            feed_kind,
            feed_id,
            position,
            WORK_PLANNING_DECISION_KIND,
            object_id.as_str(),
            work_id,
        ],
    )?;
    Ok(position)
}

/// Keyed O(1) read of the project's planning-decision feed head position
/// (`0` when no native planning decision has been recorded in this project).
pub(in crate::storage::work) fn current_project_decision_position(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<i64, StoreError> {
    Ok(connection
        .prepare_cached(
            "SELECT position
             FROM work_feed_heads
             WHERE feed_kind = ?1
               AND feed_id = ?2",
        )?
        .query_row(
            params![PROJECT_PLANNING_DECISIONS_FEED_KIND, project_id.0],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Keyed O(new native decisions) lookup of tasks that gained a native planning
/// decision strictly after `after` through `through` on the dedicated
/// `project_planning_decisions` feed, keeping planning decisions completely off
/// the project evidence feed.
pub(in crate::storage::work) fn changed_between(
    connection: &Connection,
    project_id: &ProjectId,
    after: i64,
    through: i64,
) -> Result<std::collections::BTreeSet<WorkId>, StoreError> {
    if after < 0 || through < after {
        return Err(
            crate::task_sync::TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid("planning-decision feed basis is ahead of head"),
        );
    }
    if after == through {
        return Ok(std::collections::BTreeSet::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT DISTINCT work_id
         FROM work_feed_entries
         WHERE feed_kind = ?1
           AND feed_id = ?2
           AND position > ?3
           AND position <= ?4",
    )?;
    let rows = statement
        .query_map(
            params![
                PROJECT_PLANNING_DECISIONS_FEED_KIND,
                project_id.0,
                after,
                through
            ],
            |row| row.get::<_, Option<String>>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let mut changed = std::collections::BTreeSet::new();
    for raw in rows {
        let raw = raw.ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "planning-decision feed entry is missing work_id".into(),
            )
        })?;
        let work_id = uuid::Uuid::parse_str(&raw).map(WorkId).map_err(|_| {
            StoreError::InvalidWorkProjection("invalid planning decision work id".into())
        })?;
        changed.insert(work_id);
    }
    Ok(changed)
}

fn append_decision_on(
    transaction: &Transaction<'_>,
    request: &RecordWorkPlanningDecisionRequest,
    body: String,
) -> Result<WorkNoteCapture, StoreError> {
    let item = load_work_item(transaction, request.work_id)?;
    assert_revision(&item, request.expected_work_revision)?;
    if item.project_id != request.project_id || item.lifecycle != WorkLifecycle::Open {
        return Err(StoreError::InvalidWork(
            "portable planning decisions require open work in this project".into(),
        ));
    }
    if restricted(&item.labels) {
        return Err(StoreError::InvalidWork(
            "portable planning decisions on restricted or secret tasks are refused".into(),
        ));
    }
    let work_id_str = item.work_id.0.to_string();
    let existing_position: Option<i64> = transaction
        .query_row(
            "SELECT position FROM work_feed_heads WHERE feed_kind = ?1 AND feed_id = ?2",
            params![WORK_PLANNING_DECISION_KIND, &work_id_str],
            |row| row.get(0),
        )
        .optional()?;
    let sequence = existing_position
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| StoreError::InvalidWork("planning decision sequence overflow".into()))?;
    let decision = WorkPlanningDecision {
        schema_version: SCHEMA_VERSION,
        project_id: item.project_id.clone(),
        root_id: item.root_id,
        work_id: item.work_id,
        sequence,
        body,
        actor: request.actor.clone(),
        created_at: request.recorded_at,
    };
    validate_decision_shape(&decision)?;
    let object = CanonicalObject::mint(&decision)?;
    enforce_task_file_decision_budget(
        transaction,
        &item,
        Some(SharedDecision {
            id: object.key().clone(),
            body: decision.body.clone(),
            author: SharedActor::from_actor(&decision.actor),
            recorded_at: decision.created_at,
        }),
        None,
        None,
        None,
        BudgetCheckKind::Decision,
    )?;
    let is_live_holder = item
        .active_run_id
        .map(|run_id| super::query::load_work_claim_optional(transaction, run_id))
        .transpose()?
        .flatten()
        .is_some_and(|claim| {
            claim.state == crate::domain::WorkClaimState::Active
                && claim.expires_at > request.recorded_at
                && claim.holder == request.session_id
        });
    SqliteStore::insert_object(transaction, WORK_PLANNING_DECISION_KIND, &object)?;
    append_decision_feed_entry(
        transaction,
        PROJECT_PLANNING_DECISIONS_FEED_KIND,
        &decision.project_id.0,
        object.key(),
        &work_id_str,
    )?;
    let recorded_sequence = append_decision_feed_entry(
        transaction,
        WORK_PLANNING_DECISION_KIND,
        &work_id_str,
        object.key(),
        &work_id_str,
    )?;
    debug_assert_eq!(recorded_sequence, sequence);
    Ok(WorkNoteCapture {
        non_holder: !is_live_holder,
        decision: true,
        evidence: object.key().clone(),
        checkpoint: None,
    })
}

/// O(1) check whether an un-restricted item carries any native or retained
/// portable planning decisions that would be serialized on export.
pub(super) fn item_has_decisions_on(
    transaction: &Connection,
    item: &crate::WorkItem,
) -> Result<bool, StoreError> {
    if crate::task_sync::notes::restricted(&item.labels) {
        return Ok(false);
    }
    let has_native: bool = transaction
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_feed_heads
                 WHERE feed_kind = ?1 AND feed_id = ?2 AND position > 0
             )",
        )?
        .query_row(
            params![WORK_PLANNING_DECISION_KIND, item.work_id.0.to_string()],
            |row| row.get(0),
        )?;
    if has_native {
        return Ok(true);
    }
    super::task_sync::shared::has_retained_decisions(transaction, item)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BudgetCheckKind {
    Decision,
    PlanningEdit,
    LifecycleTransition,
    ActivityGrowth,
    NoteGrowth,
}

fn latest_budget_profiles_on(
    transaction: &Connection,
    project_id: &ProjectId,
) -> Result<Vec<crate::task_sync::progress::ExportProfile>, StoreError> {
    // O(1) profile lookup from the latest folder head(s) (at most two rows) or
    // baseline head (one row); never scans retained exchange bindings. When two
    // profiles tie on `(cut_position, decision_position)` (e.g. an explicit
    // profile rebuild without intervening local work), return both tied
    // profiles so budgeting checks every applicable profile instead of breaking
    // ties on random content-addressed record IDs. When no `origin_machine`
    // alias is enrolled yet, `budget_machine_alias` reserves the maximum valid
    // 64-byte alias width even for notes-off hosts so a subsequent first
    // `--origin-machine` sync can still export local activity.
    let profiles = super::task_sync::folder_head::latest_profiles_on(transaction, project_id)?;
    if !profiles.is_empty() {
        Ok(profiles)
    } else {
        let include_notes = super::task_sync::baseline::head(transaction, project_id)?
            .is_some_and(|head| head.include_notes);
        Ok(vec![crate::task_sync::progress::ExportProfile {
            include_notes,
            origin_machine: None,
        }])
    }
}

/// Ensures a native planning edit on a decision-bearing task cannot push its
/// publishable `TaskDocument` past `MAX_FILE_BYTES` and strand immutable
/// decisions on the next ordinary sync. When `previous_item` is supplied and
/// was not previously restricted, edits that do not grow an already-oversized
/// document remain permitted.
pub(super) fn validate_decision_bearing_planning_edit_on(
    transaction: &Connection,
    item: &crate::WorkItem,
    previous_item: Option<&crate::WorkItem>,
) -> Result<(), StoreError> {
    if !item_has_decisions_on(transaction, item)? {
        return Ok(());
    }
    enforce_task_file_decision_budget(
        transaction,
        item,
        None,
        None,
        None,
        previous_item,
        BudgetCheckKind::PlanningEdit,
    )
}

/// Ensures a native lifecycle transition (`--cancel`, `--supersede`, `done`) on
/// a decision-bearing task cannot push its publishable `TaskDocument` past
/// `MAX_FILE_BYTES` and strand immutable decisions on the next ordinary sync.
pub(super) fn validate_decision_bearing_lifecycle_transition_on(
    transaction: &Connection,
    item: &crate::WorkItem,
    disposal_reason: Option<String>,
    completion: Option<crate::task_sync::SharedCompletion>,
) -> Result<(), StoreError> {
    if !item_has_decisions_on(transaction, item)? {
        return Ok(());
    }
    enforce_task_file_decision_budget(
        transaction,
        item,
        None,
        disposal_reason,
        completion,
        None,
        BudgetCheckKind::LifecycleTransition,
    )
}

/// Ensures starting or promoting a shareable local claim/handoff episode on a
/// decision-bearing task cannot push its publishable `TaskDocument` past
/// `MAX_FILE_BYTES` and strand immutable decisions on the next ordinary sync.
pub(super) fn validate_decision_bearing_activity_growth_on(
    transaction: &Connection,
    item: &crate::WorkItem,
) -> Result<(), StoreError> {
    if !item_has_decisions_on(transaction, item)? {
        return Ok(());
    }
    enforce_task_file_decision_budget(
        transaction,
        item,
        None,
        None,
        None,
        None,
        BudgetCheckKind::ActivityGrowth,
    )
}

/// Ensures appending a statically shareable ordinary note/observation on a
/// notes-on decision-bearing task cannot push its publishable `TaskDocument`
/// past `MAX_FILE_BYTES` and strand immutable decisions on the next sync.
/// Notes-off projects return immediately in O(1).
pub(super) fn validate_decision_bearing_note_growth_on(
    transaction: &Connection,
    item: &crate::WorkItem,
) -> Result<(), StoreError> {
    if !item_has_decisions_on(transaction, item)? {
        return Ok(());
    }
    let profiles = latest_budget_profiles_on(transaction, &item.project_id)?;
    if !profiles.iter().any(|profile| profile.include_notes) {
        return Ok(());
    }
    let completion = if item.lifecycle == crate::WorkLifecycle::Completed {
        let verified_durable_bounds =
            super::query::verify_restored_projection_dense_coverage(transaction, item.work_id)?;
        let latest_completion = super::query::latest_verified_completion_event_for_item(
            transaction,
            &item.project_id,
            item.work_id,
        )?;
        let latest_position = latest_completion.as_ref().map(|(position, _)| *position);
        let latest_events = latest_completion
            .into_iter()
            .map(|(_, event)| event)
            .collect::<Vec<_>>();
        crate::storage::graph_snapshot::original_completion_from_events_indexed(
            transaction,
            item,
            &latest_events,
        )?
        .map(|original| {
            super::task_sync::shared::completion_for_exchange(
                transaction,
                item,
                &original,
                &verified_durable_bounds,
                latest_position,
            )
        })
        .transpose()?
    } else {
        None
    };
    enforce_task_file_decision_budget(
        transaction,
        item,
        None,
        None,
        completion,
        None,
        BudgetCheckKind::NoteGrowth,
    )
}

/// Ensures locally appending `candidate` (or editing / transitioning / growing
/// a decision-bearing task) keeps the task's prospective planning document
/// within the exchange's per-file byte limit (`directory::MAX_FILE_BYTES`,
/// 1 MiB) using bounded SQLite reads (no event-history replay or Git snapshot
/// fallback). Concurrent multi-host decision unions that still exceed the limit
/// are caught as a recoverable `decision_size_limit` hold on import.
fn enforce_task_file_decision_budget(
    transaction: &Connection,
    item: &crate::WorkItem,
    candidate: Option<SharedDecision>,
    disposal_reason: Option<String>,
    completion: Option<crate::task_sync::SharedCompletion>,
    previous_item: Option<&crate::WorkItem>,
    kind: BudgetCheckKind,
) -> Result<(), StoreError> {
    let profiles = latest_budget_profiles_on(transaction, &item.project_id)?;
    let prerequisites = super::query::load_prerequisite_projection_ids(transaction, item.work_id)?;
    let mut blockers = super::query::load_active_blocker_projections(transaction, item.work_id)?
        .into_iter()
        .map(|blocker| crate::task_sync::SharedBlocker {
            blocker_id: blocker.blocker_id,
            kind: blocker.kind,
            detail: blocker.detail,
            created_by: SharedActor::from_actor(&blocker.created_by),
            created_at: blocker.created_at,
        })
        .collect::<Vec<_>>();
    blockers.sort_by(|a, b| a.blocker_id.cmp(&b.blocker_id));
    let mut decisions = super::task_sync::shared::retained_decisions(transaction, item)?;
    let native = native_shared_decisions(transaction, &item.project_id, item.work_id)?;
    super::task_sync::shared::merge_decisions(&mut decisions, native)?;
    if let Some(candidate) = candidate {
        super::task_sync::shared::merge_decisions(&mut decisions, [candidate])?;
    }
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap_or(1024 * 1024);
    for profile in &profiles {
        let include_notes = profile.include_notes;
        let notes_machine = Some(super::task_sync::shared::budget_machine_alias(profile));
        let notes = if include_notes {
            super::task_sync::shared::capture_notes_for_budget(transaction, item, notes_machine)?
        } else {
            Vec::new()
        };
        let activity = match super::task_sync::shared::capture_activity_for_budget_bounded(
            transaction,
            item,
            profile.origin_machine.as_deref(),
        )? {
            super::task_sync::shared::BudgetActivity::Activity(mut activity) => {
                super::task_sync::shared::reserve_current_local_activity_closure(
                    transaction,
                    item,
                    &mut activity,
                )?;
                activity
            }
            super::task_sync::shared::BudgetActivity::ExceedsLimit => {
                if let Some(prev) =
                    previous_item.filter(|prev| !crate::task_sync::notes::restricted(&prev.labels))
                {
                    let scalar_len = |target: &crate::WorkItem| -> Result<usize, StoreError> {
                        let doc = crate::task_sync::TaskDocument {
                            id: target.work_id,
                            external_ref: target.external_ref.clone(),
                            title: target.title.clone(),
                            outcome: target.outcome.clone(),
                            acceptance: target.acceptance.clone(),
                            acceptance_bindings: target.acceptance_bindings.clone(),
                            evaluation_mode: target.evaluation_mode,
                            kind: target.kind,
                            priority: target.priority,
                            labels: target.labels.clone(),
                            assigned_to: target.assigned_to.clone(),
                            deferred_until: target.deferred_until,
                            lifecycle: target.lifecycle,
                            parent_id: target.parent_id,
                            child_requirement: target.child_requirement,
                            prerequisites: Vec::new(),
                            blockers: Vec::new(),
                            superseded_by: target.superseded_by,
                            disposal_reason: None,
                            completion: None,
                            notes: Vec::new(),
                            decisions: Vec::new(),
                            activity: std::collections::BTreeMap::new(),
                        };
                        Ok(crate::task_sync::pretty(&doc)
                            .map_err(|error| StoreError::InvalidWork(error.to_string()))?
                            .len())
                    };
                    if scalar_len(item)? <= scalar_len(prev)? {
                        continue;
                    }
                }
                return Err(budget_limit_refusal(kind, None, limit));
            }
        };
        let document = crate::task_sync::TaskDocument {
            id: item.work_id,
            external_ref: item.external_ref.clone(),
            title: item.title.clone(),
            outcome: item.outcome.clone(),
            acceptance: item.acceptance.clone(),
            acceptance_bindings: item.acceptance_bindings.clone(),
            evaluation_mode: item.evaluation_mode,
            kind: item.kind,
            priority: item.priority,
            labels: item.labels.clone(),
            assigned_to: item.assigned_to.clone(),
            deferred_until: item.deferred_until,
            lifecycle: item.lifecycle,
            parent_id: item.parent_id,
            child_requirement: item.child_requirement,
            prerequisites: prerequisites.clone(),
            blockers: blockers.clone(),
            superseded_by: item.superseded_by,
            disposal_reason: disposal_reason.clone(),
            completion: completion.clone(),
            notes,
            decisions: decisions.clone(),
            activity,
        };
        let encoded = crate::task_sync::pretty(&document)
            .map_err(|error| StoreError::InvalidWork(error.to_string()))?;
        if encoded.len() > limit {
            // Only exempt non-growing edits when the pre-edit item was already
            // unrestricted; removing `restricted`/`secret`/`secret-ref` discloses
            // withheld decisions/notes/activity and must fit within `limit`.
            if let Some(prev) =
                previous_item.filter(|prev| !crate::task_sync::notes::restricted(&prev.labels))
            {
                let mut prev_document = document;
                prev_document.external_ref.clone_from(&prev.external_ref);
                prev_document.title.clone_from(&prev.title);
                prev_document.outcome.clone_from(&prev.outcome);
                prev_document.acceptance.clone_from(&prev.acceptance);
                prev_document
                    .acceptance_bindings
                    .clone_from(&prev.acceptance_bindings);
                prev_document.evaluation_mode = prev.evaluation_mode;
                prev_document.kind = prev.kind;
                prev_document.priority = prev.priority;
                prev_document.labels.clone_from(&prev.labels);
                prev_document.assigned_to.clone_from(&prev.assigned_to);
                prev_document.deferred_until = prev.deferred_until;
                prev_document.lifecycle = prev.lifecycle;
                prev_document.parent_id = prev.parent_id;
                prev_document.child_requirement = prev.child_requirement;
                prev_document.superseded_by = prev.superseded_by;
                let prev_encoded = crate::task_sync::pretty(&prev_document)
                    .map_err(|error| StoreError::InvalidWork(error.to_string()))?;
                if prev_encoded.len() > limit && encoded.len() <= prev_encoded.len() {
                    continue;
                }
            }
            return Err(budget_limit_refusal(kind, Some(encoded.len()), limit));
        }
    }
    Ok(())
}

fn budget_limit_refusal(kind: BudgetCheckKind, bytes: Option<usize>, limit: usize) -> StoreError {
    let size_phrase = match bytes {
        Some(len) => format!("would reach {len} bytes and exceed the {limit} byte sync limit"),
        None => format!("exceeds the {limit} byte sync limit"),
    };
    StoreError::InvalidWork(match kind {
        BudgetCheckKind::Decision => format!(
            "portable planning decision refused: task file {size_phrase}; shorten the decision or split follow-up work onto a child task",
        ),
        BudgetCheckKind::LifecycleTransition => format!(
            "lifecycle transition refused on decision-bearing task: task file {size_phrase}; shorten the reason or summary, label the task restricted, or split follow-up work onto a child task",
        ),
        BudgetCheckKind::ActivityGrowth => format!(
            "claim, handoff, or transferred-claim action refused on decision-bearing task: task file {size_phrase}; label the task restricted or split follow-up work onto a child task",
        ),
        BudgetCheckKind::NoteGrowth => format!(
            "note refused on decision-bearing task: task file {size_phrase}; shorten the note, label the task restricted, or split follow-up work onto a child task",
        ),
        BudgetCheckKind::PlanningEdit => format!(
            "planning edit refused on decision-bearing task: task file {size_phrase}; shorten the edit, label the task restricted, or split follow-up work onto a child task",
        ),
    })
}

fn validate_decision_body(value: &str) -> Result<String, StoreError> {
    if value.trim().is_empty() {
        return Err(StoreError::InvalidWork(format!(
            "{} must not be empty",
            crate::storage::refusal_labels::NOTE_SUMMARY
        )));
    }
    if value.len() > MAX_WORK_NOTE_BYTES {
        return Err(StoreError::WorkNoteTooLarge {
            bytes: value.len(),
            limit: MAX_WORK_NOTE_BYTES,
        });
    }
    Ok(value.to_owned())
}

pub(super) fn validate_decision_shape(decision: &WorkPlanningDecision) -> Result<(), StoreError> {
    if decision.schema_version != SCHEMA_VERSION || decision.sequence <= 0 {
        return Err(StoreError::InvalidWorkProjection(
            "invalid planning decision schema or sequence".into(),
        ));
    }
    if decision.body.len() > MAX_WORK_NOTE_BYTES || decision.body.trim().is_empty() {
        return Err(StoreError::InvalidWorkProjection(
            "invalid planning decision body".into(),
        ));
    }
    let shared_actor = SharedActor::from_actor(&decision.actor);
    validate_shared_actor(&shared_actor)?;
    if author_exclusion(&shared_actor.actor_id).is_some()
        || author_exclusion(&shared_actor.actor_kind).is_some()
    {
        return Err(StoreError::InvalidWorkProjection(
            "planning decision actor is excluded from sharing".into(),
        ));
    }
    Ok(())
}

/// Keyed O(decisions on this item) lookup of native planning decision IDs
/// via the dedicated per-item `work_planning_decision` feed without walking
/// unrelated project-feed events or planning revisions.
pub(in crate::storage::work) fn native_decision_ids_for_item(
    connection: &Connection,
    _project_id: &ProjectId,
    work_id: WorkId,
) -> Result<Vec<ObjectId>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT object_id
         FROM work_feed_entries
         WHERE feed_kind = ?1
           AND feed_id = ?2
         ORDER BY position ASC",
    )?;
    let ids = statement
        .query_map(
            params![WORK_PLANNING_DECISION_KIND, work_id.0.to_string()],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(test)]
    super::cost::sql("native_decision_ids_for_item", &statement);
    ids.into_iter()
        .map(|stored| {
            ObjectId::from_stored(stored).ok_or_else(|| {
                StoreError::InvalidWorkProjection("invalid planning decision object id".into())
            })
        })
        .collect()
}

/// Indexed O(task feed entries) lookup of native planning decisions for one item.
pub(in crate::storage::work) fn native_decisions_for_item(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
) -> Result<Vec<(ObjectId, WorkPlanningDecision)>, StoreError> {
    let ids = native_decision_ids_for_item(connection, project_id, work_id)?;
    let mut decisions = Vec::with_capacity(ids.len());
    for id in ids {
        let decision: WorkPlanningDecision =
            load_typed_work_object(connection, &id, WORK_PLANNING_DECISION_KIND)?;
        if decision.project_id != *project_id || decision.work_id != work_id {
            return Err(StoreError::InvalidWorkProjection(
                "planning decision crosses its work or project scope".into(),
            ));
        }
        validate_decision_shape(&decision)?;
        decisions.push((id, decision));
    }
    Ok(decisions)
}

/// Indexed O(task feed entries) lookup of native planning decisions for one item
/// projected directly to [`SharedDecision`].
pub(in crate::storage::work) fn native_shared_decisions(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
) -> Result<Vec<SharedDecision>, StoreError> {
    Ok(native_decisions_for_item(connection, project_id, work_id)?
        .into_iter()
        .map(|(id, decision)| SharedDecision {
            id,
            body: decision.body,
            author: SharedActor::from_actor(&decision.actor),
            recorded_at: decision.created_at,
        })
        .collect())
}

/// Keyed O(1) existence check for any native planning decision on `work_id`.
pub(in crate::storage::work) fn has_native_decisions(
    connection: &Connection,
    work_id: WorkId,
) -> Result<bool, StoreError> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_feed_heads
                 WHERE feed_kind = ?1 AND feed_id = ?2
             )",
        )?
        .query_row(
            params![WORK_PLANNING_DECISION_KIND, work_id.0.to_string()],
            |row| row.get::<_, bool>(0),
        )?)
}

/// O(log N) scoped lookup of one native planning decision using the unique
/// `work_feed_entries(feed_kind, feed_id, object_id)` index. Checks project,
/// kind, and `work_id` BEFORE reading `objects.canonical_json`, so a foreign
/// task's or foreign project's body is never read or decoded.
pub(in crate::storage::work) fn load_native_decision(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    id: &ObjectId,
) -> Result<Option<WorkPlanningDecision>, StoreError> {
    let bytes: Option<Vec<u8>> = connection
        .prepare_cached(
            "SELECT obj.canonical_json
             FROM work_feed_entries AS entry
             JOIN objects AS obj
               ON obj.object_id = entry.object_id
             WHERE entry.feed_kind = ?5
               AND entry.feed_id = ?1
               AND entry.object_id = ?2
               AND entry.object_kind = ?3
               AND entry.work_id = ?4
               AND obj.object_kind = ?3
             LIMIT 1",
        )?
        .query_row(
            params![
                project_id.0,
                id.as_str(),
                WORK_PLANNING_DECISION_KIND,
                work_id.0.to_string(),
                PROJECT_PLANNING_DECISIONS_FEED_KIND,
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let decision: WorkPlanningDecision = CanonicalObject::stored(id, bytes)?.decode()?;
    if decision.project_id != *project_id || decision.work_id != work_id {
        return Ok(None);
    }
    validate_decision_shape(&decision)?;
    Ok(Some(decision))
}

/// O(log N) existence check for a native planning decision scoped strictly to
/// `project_id` and `work_id` without reading `canonical_json`.
pub(in crate::storage::work) fn is_native_decision_for_item(
    connection: &Connection,
    project_id: &ProjectId,
    work_id: WorkId,
    id: &ObjectId,
) -> Result<bool, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_feed_entries
             WHERE feed_kind = ?5
               AND feed_id = ?1
               AND object_id = ?2
               AND object_kind = ?3
               AND work_id = ?4
         )",
    )?;
    let exists = statement.query_row(
        params![
            project_id.0,
            id.as_str(),
            WORK_PLANNING_DECISION_KIND,
            work_id.0.to_string(),
            PROJECT_PLANNING_DECISIONS_FEED_KIND,
        ],
        |row| row.get::<_, bool>(0),
    )?;
    #[cfg(test)]
    super::cost::sql("is_native_decision_for_item", &statement);
    Ok(exists)
}

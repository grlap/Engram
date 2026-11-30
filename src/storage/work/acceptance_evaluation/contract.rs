//! Acceptance currency is derived from immutable full-item snapshots. Stored
//! evaluations and ordinary planning revisions keep their existing meaning.

use super::{citation_position, work_snapshot_before};
use crate::domain::{
    AcceptanceBinding, AcceptanceEvaluation, AcceptanceEvaluationMode, WorkItem, WorkRunId,
};
use crate::storage::work::query::{
    canonical_work_event_at_position, restored_record_before_report,
    visit_acceptance_revisions_reverse,
};
use crate::storage::{SqliteStore, StoreError};
use crate::{CanonicalObject, ObjectId};
use rusqlite::Connection;

pub(in crate::storage::work) fn same_contract(left: &WorkItem, right: &WorkItem) -> bool {
    matches_contract(
        left,
        &right.outcome,
        &right.acceptance,
        &right.acceptance_bindings,
        right.evaluation_mode,
    )
}

fn matches_contract(
    item: &WorkItem,
    outcome: &str,
    criteria: &[String],
    bindings: &[AcceptanceBinding],
    mode: Option<AcceptanceEvaluationMode>,
) -> bool {
    item.outcome == outcome
        && item.acceptance == criteria
        && item.acceptance_bindings == bindings
        && item.evaluation_mode == mode
}

fn invalid(item: &WorkItem) -> StoreError {
    StoreError::InvalidWorkProjection(format!(
        "acceptance-contract history check failed for work item {:?} at revision {}: no consistent native revision chain or validated restored baseline",
        item.work_id, item.revision
    ))
}

/// The general revision at the start of the current uninterrupted contract.
/// A metadata edit preserves this value; changing and then restoring a
/// contract starts another suffix, rather than reviving an earlier judgment.
pub(in crate::storage::work) fn basis_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<i64, StoreError> {
    crate::storage::work::query::on_one_snapshot(connection, |connection| {
        basis_on_snapshot(connection, item, None)
    })
}

pub(in crate::storage::work) fn revision_is_current(
    connection: &Connection,
    item: &WorkItem,
    revision: i64,
) -> Result<bool, StoreError> {
    if revision >= item.revision {
        return Ok(revision == item.revision);
    }
    Ok(revision >= basis_on(connection, item)?)
}

/// A historical check between revisions at which native work bindings were
/// recorded. Stop at the older bound and require a native snapshot there.
pub(in crate::storage::work) fn native_revision_is_current_at(
    connection: &Connection,
    item: &WorkItem,
    revision: i64,
) -> Result<bool, StoreError> {
    crate::storage::work::query::on_one_snapshot(connection, |connection| {
        Ok(revision >= basis_on_snapshot(connection, item, Some(revision))?)
    })
}

fn basis_on_snapshot(
    connection: &Connection,
    item: &WorkItem,
    stop_at_native_revision: Option<i64>,
) -> Result<i64, StoreError> {
    let mut previous = item.revision;
    let mut basis_position = None;
    let mut boundary = false;
    let mut first_report = None;
    visit_acceptance_revisions_reverse(
        connection,
        item.work_id,
        item.revision,
        |position, snapshot| {
            if snapshot.work_id != item.work_id
                || snapshot.project_id != item.project_id
                || snapshot.item_id != item.work_id
                || snapshot.item_project != item.project_id
                || snapshot.revision > previous
                || snapshot.revision < previous.saturating_sub(1)
            {
                return Err(invalid(item));
            }
            if !matches_contract(
                item,
                &snapshot.outcome,
                &snapshot.acceptance,
                snapshot.acceptance_bindings.as_deref().unwrap_or_default(),
                snapshot.evaluation_mode,
            ) {
                if basis_position.is_none() {
                    return Err(invalid(item));
                }
                boundary = true;
                return Ok(false);
            }
            basis_position = Some(position);
            previous = snapshot.revision;
            if snapshot.transition == "completion_reported" {
                first_report = Some(snapshot.report.ok_or_else(|| invalid(item))?);
            }
            if stop_at_native_revision == Some(previous)
                || matches!(snapshot.transition.as_str(), "created" | "reopened")
            {
                boundary = true;
                return Ok(false);
            }
            Ok(true)
        },
    )?;
    if let Some(position) = basis_position {
        let event = canonical_work_event_at_position(connection, item.work_id, position)?;
        if event.work_id != item.work_id
            || event.project_id != item.project_id
            || event.work.work_id != item.work_id
            || event.work.project_id != item.project_id
            || event.work.revision != previous
            || !same_contract(item, &event.work)
        {
            return Err(invalid(item));
        }
    }
    if boundary || stop_at_native_revision.is_some() {
        return Ok(previous);
    }
    // Restored history is an inert validated baseline, not permission to
    // invent snapshots from before this store's history began.
    if let Some((record_id, restored)) =
        restored_record_before_report(connection, item, first_report.as_ref())?
        && restored.project_id == item.project_id
        && restored.item.work_id == item.work_id
        && (previous == 1 || (basis_position.is_some() && previous == 2))
    {
        // Graph loading has no bindings; task-sync's immutable import origin
        // retains them. Read that origin, not the latest shared planning head.
        let bindings =
            super::super::task_sync::original_acceptance_bindings(connection, item, &record_id)?;
        return Ok(
            if matches_contract(
                item,
                &restored.item.outcome,
                &restored.item.acceptance,
                &bindings,
                restored.item.evaluation_mode,
            ) {
                1
            } else if basis_position.is_some() {
                previous
            } else {
                return Err(invalid(item));
            },
        );
    }
    Err(invalid(item))
}

pub(super) fn judgment_is_current(
    connection: &Connection,
    item: &WorkItem,
    run_id: WorkRunId,
    evaluation: &ObjectId,
    record: &AcceptanceEvaluation,
) -> Result<bool, StoreError> {
    let position =
        citation_position(connection, run_id, evaluation)?.ok_or_else(|| invalid(item))?;
    let judged = work_snapshot_before(connection, run_id, item.work_id, position)?
        .ok_or_else(|| invalid(item))?;
    if record.work_id != judged.work_id
        || record.project_id != judged.project_id
        || record.root_id != judged.root_id
        || judged.active_run_id != Some(run_id)
    {
        return Err(invalid(item));
    }
    if record.work_revision != judged.revision
        || record.work_revision_hash != *CanonicalObject::freeze(&judged)?.key()
        || record.criteria != judged.acceptance
    {
        // A saved judgment that no longer reproduces the located snapshot
        // needs a fresh evaluation; its fingerprint is not an integrity key.
        return Ok(false);
    }
    Ok(same_contract(item, &judged) && revision_is_current(connection, item, judged.revision)?)
}

impl SqliteStore {
    /// Returns the acceptance basis for a work snapshot read from this store.
    ///
    /// Pass this value in `RecordAcceptanceEvaluationRequest::expected_work_revision`.
    /// Planning updates continue to use the item's ordinary revision.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot validate the snapshot's acceptance
    /// contract history.
    pub fn acceptance_basis(&self, item: &WorkItem) -> Result<i64, StoreError> {
        basis_on(&self.connection, item)
    }
}

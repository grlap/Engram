//! Attributed work observations that carry no live execution authority.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{ActorContext, ProjectId, ProvenanceLink, ProvenanceRelation, SessionId, WorkId};
use crate::ObjectId;

/// Bounds all initial observations in one root creation or decomposition.
pub(crate) const MAX_INITIAL_WORK_NOTES: usize = 16;

/// UTF-8 body limit at native and shared-note write boundaries.
pub(crate) const MAX_WORK_NOTE_BYTES: usize = 64 * 1024;

pub(crate) fn validate_initial_work_note_count(count: usize) -> Result<(), String> {
    if count > MAX_INITIAL_WORK_NOTES {
        return Err(format!(
            "initial notes count {count} exceeds limit {MAX_INITIAL_WORK_NOTES}"
        ));
    }
    Ok(())
}

pub(crate) fn normalize_initial_work_notes(notes: &[String]) -> Result<Vec<String>, String> {
    validate_initial_work_note_count(notes.len())?;
    notes
        .iter()
        .enumerate()
        .map(|(index, note)| {
            let note = note.trim();
            if note.is_empty() {
                Err(format!("initial note {} must not be blank", index + 1))
            } else {
                Ok(note.to_owned())
            }
        })
        .collect()
}

pub(crate) const NON_HOLDER_NOTE_SOURCE: &str = "work_observation:non_holder";
pub(crate) const NON_HOLDER_NOTE_REFERENCE: &str = "non_holder";

/// Immutable status-note qualification, derived by the capture transaction.
/// It describes accountability, never claim or completion authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StatusNoteRole {
    Owner,
    Peer,
}

pub(crate) const STATUS_NOTE_SOURCE: &str = "work_note:status";

pub(crate) fn validate_status_capture_actor(actor: &ActorContext) -> Result<(), String> {
    if actor
        .provenance_chain
        .iter()
        .any(|link| link.source == STATUS_NOTE_SOURCE)
    {
        return Err(
            "status qualification is recorded by storage, not supplied by the caller".into(),
        );
    }
    Ok(())
}

pub(crate) fn status_note_role(actor: &ActorContext) -> Option<StatusNoteRole> {
    let mut links = actor
        .provenance_chain
        .iter()
        .filter(|link| link.source == STATUS_NOTE_SOURCE);
    let link = links.next()?;
    if links.next().is_some() || link.relation != ProvenanceRelation::DerivedFrom {
        return None;
    }
    match link.reference.as_deref() {
        Some("owner") => Some(StatusNoteRole::Owner),
        Some("peer") => Some(StatusNoteRole::Peer),
        _ => None,
    }
}

/// Never trust a caller-supplied qualification; storage installs its decision.
pub(crate) fn status_note_actor(
    mut actor: ActorContext,
    role: Option<StatusNoteRole>,
) -> ActorContext {
    actor
        .provenance_chain
        .retain(|link| link.source != STATUS_NOTE_SOURCE);
    if let Some(role) = role {
        actor.provenance_chain.push(ProvenanceLink {
            relation: ProvenanceRelation::DerivedFrom,
            source: STATUS_NOTE_SOURCE.into(),
            reference: Some(
                match role {
                    StatusNoteRole::Owner => "owner",
                    StatusNoteRole::Peer => "peer",
                }
                .into(),
            ),
        });
    }
    actor
}

pub(crate) fn captured_note_actor(actor: &ActorContext, status: bool, owner: bool) -> ActorContext {
    status_note_actor(
        actor.clone(),
        status.then_some(if owner {
            StatusNoteRole::Owner
        } else {
            StatusNoteRole::Peer
        }),
    )
}

pub(crate) fn is_non_holder_note_marker(link: &ProvenanceLink) -> bool {
    link.relation == ProvenanceRelation::DerivedFrom
        && link.source == NON_HOLDER_NOTE_SOURCE
        && link.reference.as_deref() == Some(NON_HOLDER_NOTE_REFERENCE)
}

/// Mark authority-free observation provenance without rewriting asserted context.
/// The caller supplies creation or standalone-note tool/reason defaults.
pub(crate) fn non_holder_note_actor(mut actor: ActorContext) -> ActorContext {
    actor.provenance_chain.push(ProvenanceLink {
        relation: ProvenanceRelation::DerivedFrom,
        source: NON_HOLDER_NOTE_SOURCE.into(),
        reference: Some(NON_HOLDER_NOTE_REFERENCE.into()),
    });
    actor
}

const PEER_CHILD_PROPOSAL_SOURCE: &str = "work_planning:peer_child_proposal";
const PEER_CHILD_PROPOSAL_REFERENCE: &str = "optional_child";

pub(crate) fn peer_child_proposal_actor(mut actor: ActorContext) -> ActorContext {
    actor.provenance_chain.push(ProvenanceLink {
        relation: ProvenanceRelation::DerivedFrom,
        source: PEER_CHILD_PROPOSAL_SOURCE.into(),
        reference: Some(PEER_CHILD_PROPOSAL_REFERENCE.into()),
    });
    actor
}

pub(crate) fn is_peer_child_proposal_marker(link: &ProvenanceLink) -> bool {
    link.relation == ProvenanceRelation::DerivedFrom
        && link.source == PEER_CHILD_PROPOSAL_SOURCE
        && link.reference.as_deref() == Some(PEER_CHILD_PROPOSAL_REFERENCE)
}

/// The immutable planning state observed by a non-holder, not an execution grant.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkObservationBasis {
    NativeEvent { event: ObjectId },
    RestoredRecord { record: ObjectId },
}

/// A non-holder's note on open work. It enters project/root feeds only and
/// never supplies a run checkpoint, contribution or completion-seal credit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkObservation {
    pub schema_version: u16,
    pub project_id: ProjectId,
    pub root_id: WorkId,
    pub work_id: WorkId,
    pub work_revision: i64,
    pub basis: WorkObservationBasis,
    pub sequence: i64,
    pub summary: String,
    pub refs: Vec<String>,
    pub actor: ActorContext,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Serialize)]
pub(crate) struct RecordWorkObservationRequest {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub status: bool,
    pub project_id: ProjectId,
    pub work_id: WorkId,
    pub expected_work_revision: i64,
    pub session_id: SessionId,
    pub summary: String,
    pub refs: Vec<String>,
    pub actor: ActorContext,
    pub idempotency_key: String,
    pub recorded_at: DateTime<Utc>,
}

/// Canonical object kind for an explicit portable planning decision.
pub const WORK_PLANNING_DECISION_KIND: &str = "work_planning_decision";

/// An explicit portable planning decision on open work. It carries no
/// execution, approval, gate, or acceptance-evidence authority, never enters
/// `--notes` evidence catalogs, and travels in task planning exchange even
/// when broad work-note export is off.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkPlanningDecision {
    pub schema_version: u16,
    pub project_id: ProjectId,
    pub root_id: WorkId,
    pub work_id: WorkId,
    pub sequence: i64,
    pub body: String,
    pub actor: ActorContext,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Serialize)]
pub(crate) struct RecordWorkPlanningDecisionRequest {
    pub project_id: ProjectId,
    pub work_id: WorkId,
    pub expected_work_revision: i64,
    pub session_id: SessionId,
    pub body: String,
    pub actor: ActorContext,
    pub idempotency_key: String,
    pub recorded_at: DateTime<Utc>,
}

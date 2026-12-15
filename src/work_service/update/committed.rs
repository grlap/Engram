//! Commit proof retained while a note, gate, or update response is being completed.

use serde::Deserialize;

use super::{
    ObjectId, StoreError, WorkClaimId, WorkId, WorkLifecycle, WorkMutationReceipt, WorkNoteCapture,
    WorkRunId, WorkUpdateInput, WorkUpdateResult,
};

pub(crate) const UPDATE_COMMITTED_REMINDER: &str =
    "the mutation committed; read the updated item before another write";

pub(crate) struct WorkGateIntent<'a> {
    pub(crate) name: &'a str,
    pub(crate) failed: &'a [String],
    pub(crate) evidence_ref: Option<&'a str>,
}

/// Durable identity proven by a committed core mutation.
pub(crate) enum CommittedMutationDetail {
    NoteOrGate {
        evidence: ObjectId,
        checkpoint: Option<ObjectId>,
        non_holder: bool,
    },
    Update(Box<CommittedUpdateIdentity>),
}

/// Actual durable identity returned by a committed core `update` mutation.
#[derive(Default)]
pub(crate) struct CommittedUpdateIdentity {
    pub(crate) revision: Option<i64>,
    pub(crate) lifecycle: Option<WorkLifecycle>,
    pub(crate) blocker: Option<String>,
    pub(crate) cleared_blocker: Option<String>,
    pub(crate) run_id: Option<WorkRunId>,
    pub(crate) generation: Option<i64>,
    pub(crate) claim_id: Option<WorkClaimId>,
    pub(crate) claim_fence: Option<i64>,
    pub(crate) waiver_recorded: Option<bool>,
    pub(crate) parent_ref: Option<String>,
    pub(crate) required_child_waived: bool,
    pub(crate) superseded_by: Option<WorkId>,
    pub(crate) waived_child: Option<WorkId>,
    pub(crate) waived_child_revision: Option<i64>,
    pub(crate) evidence: Option<ObjectId>,
    pub(crate) checkpoint: Option<ObjectId>,
}

/// Lazy lookup metadata retained only when an outer `receipt_enrichment`
/// failure may still need durable identity that was intentionally omitted
/// during successful replay to avoid extra queries on the happy path.
pub(super) enum CommittedUpdateFallback {
    UnblockCleared {
        work_id: WorkId,
        revision: i64,
    },
    LegacyWaiver {
        core_operation: &'static str,
        scoped_key: String,
    },
}

/// Created only from a successful core capture or its durable replay. It is
/// request-local: registration and protocol attempts never establish this proof.
pub(crate) struct CommittedMutation {
    pub(crate) operation: String,
    pub(crate) work_ref: String,
    pub(crate) detail: CommittedMutationDetail,
    pub(crate) phase: &'static str,
    fallback: Option<CommittedUpdateFallback>,
}

#[derive(Clone, Copy)]
pub(in crate::work_service) enum UpdateOperation {
    Claim,
    ClaimNextReady,
    Release,
    Checkpoint,
    Evidence,
    Block,
    Unblock,
    Revise,
    AddPrerequisite,
    RemovePrerequisite,
    Reopen,
    Cancel,
    Reject,
    Supersede,
    Detach,
    WaiveRequiredChild,
}

impl UpdateOperation {
    pub(in crate::work_service) fn from_input(input: &WorkUpdateInput) -> Self {
        match input {
            WorkUpdateInput::Claim { .. } => Self::Claim,
            WorkUpdateInput::ClaimNextReady { .. } => Self::ClaimNextReady,
            WorkUpdateInput::Release { .. } => Self::Release,
            WorkUpdateInput::Checkpoint { .. } => Self::Checkpoint,
            WorkUpdateInput::Evidence { .. } => Self::Evidence,
            WorkUpdateInput::Block { .. } => Self::Block,
            WorkUpdateInput::Unblock { .. } => Self::Unblock,
            WorkUpdateInput::Revise { .. } => Self::Revise,
            WorkUpdateInput::AddPrerequisite { .. } => Self::AddPrerequisite,
            WorkUpdateInput::RemovePrerequisite { .. } => Self::RemovePrerequisite,
            WorkUpdateInput::Reopen { .. } => Self::Reopen,
            WorkUpdateInput::Cancel { .. } => Self::Cancel,
            WorkUpdateInput::Reject { .. } => Self::Reject,
            WorkUpdateInput::Supersede { .. } => Self::Supersede,
            WorkUpdateInput::Detach { .. } => Self::Detach,
            WorkUpdateInput::WaiveRequiredChild { .. } => Self::WaiveRequiredChild,
        }
    }

    pub(in crate::work_service) fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::ClaimNextReady => "claim_next_ready",
            Self::Release => "release",
            Self::Checkpoint => "checkpoint",
            Self::Evidence => "evidence",
            Self::Block => "block",
            Self::Unblock => "unblock",
            Self::Revise => "revise",
            Self::AddPrerequisite => "add_prerequisite",
            Self::RemovePrerequisite => "remove_prerequisite",
            Self::Reopen => "reopen",
            Self::Cancel => "cancel",
            Self::Reject => "reject",
            Self::Supersede => "supersede",
            Self::Detach => "detach",
            Self::WaiveRequiredChild => "waive_required_child",
        }
    }

    fn parse(operation: &str) -> Option<Self> {
        match operation {
            "claim" => Some(Self::Claim),
            "claim_next_ready" => Some(Self::ClaimNextReady),
            "release" => Some(Self::Release),
            "checkpoint" => Some(Self::Checkpoint),
            "evidence" => Some(Self::Evidence),
            "block" => Some(Self::Block),
            "unblock" => Some(Self::Unblock),
            "revise" => Some(Self::Revise),
            "add_prerequisite" => Some(Self::AddPrerequisite),
            "remove_prerequisite" => Some(Self::RemovePrerequisite),
            "reopen" => Some(Self::Reopen),
            "cancel" => Some(Self::Cancel),
            "reject" => Some(Self::Reject),
            "supersede" => Some(Self::Supersede),
            "detach" => Some(Self::Detach),
            "waive_required_child" => Some(Self::WaiveRequiredChild),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ItemReceiptIdentity {
    #[serde(default)]
    short_ref: Option<String>,
    #[serde(default)]
    work_id: Option<WorkId>,
    #[serde(default)]
    revision: Option<i64>,
    #[serde(default)]
    lifecycle: Option<WorkLifecycle>,
    #[serde(default)]
    superseded_by: Option<WorkId>,
}

#[derive(Deserialize)]
struct ReopenReceiptIdentity {
    run_id: WorkRunId,
    generation: i64,
}

#[derive(Deserialize)]
struct ShapedRejectIdentity {
    #[serde(default)]
    revision: Option<i64>,
    #[serde(default)]
    lifecycle: Option<WorkLifecycle>,
    #[serde(default)]
    parent_ref: Option<String>,
}

#[derive(Deserialize)]
struct BlockerReceiptIdentity {
    blocker_id: String,
}

#[derive(Deserialize)]
struct ReleaseReceiptIdentity {
    claim_id: WorkClaimId,
    fence: i64,
    #[serde(default)]
    waiver_recorded: Option<bool>,
}

#[derive(Deserialize)]
struct ClaimReceiptIdentity {
    claim_id: WorkClaimId,
    fence: i64,
}

#[derive(Deserialize)]
struct WaiverReceiptIdentity {
    #[serde(default)]
    work_id: Option<WorkId>,
    #[serde(default)]
    work_revision: Option<i64>,
}

impl CommittedMutation {
    pub(super) fn capture(
        slot: &mut Option<Self>,
        operation: &'static str,
        work_ref: &str,
        capture: &WorkNoteCapture,
    ) {
        *slot = Some(Self {
            operation: operation.to_owned(),
            work_ref: work_ref.to_owned(),
            detail: CommittedMutationDetail::NoteOrGate {
                evidence: capture.evidence.clone(),
                checkpoint: capture.checkpoint.clone(),
                non_holder: capture.non_holder,
            },
            phase: "response_projection",
            fallback: None,
        });
    }

    pub(crate) fn phase(slot: &mut Option<Self>, phase: &'static str) {
        if let Some(committed) = slot {
            committed.phase = phase;
        }
    }

    pub(super) fn replay(
        slot: &mut Option<Self>,
        operation: &'static str,
        receipt: &WorkMutationReceipt,
        evidence: &WorkMutationReceipt,
        non_holder: bool,
    ) -> Result<(), StoreError> {
        let capture = WorkNoteCapture {
            non_holder,
            evidence: serde_json::from_value(evidence.result.clone())?,
            checkpoint: (receipt.result != evidence.result)
                .then(|| serde_json::from_value(receipt.result.clone()))
                .transpose()?,
        };
        Self::capture(slot, operation, &receipt.work_ref, &capture);
        Ok(())
    }

    pub(super) fn capture_update(
        slot: &mut Option<Self>,
        kind: UpdateOperation,
        fallback_work_ref: &str,
        receipt: &serde_json::Value,
    ) {
        let mut work_ref = fallback_work_ref.to_owned();
        let mut identity = CommittedUpdateIdentity::default();
        match kind {
            UpdateOperation::Detach => {
                if let Ok(item) = serde_json::from_value::<ItemReceiptIdentity>(receipt.clone()) {
                    if let Some(short_ref) = item.short_ref {
                        work_ref = short_ref;
                    } else if let Some(work_id) = item.work_id {
                        work_ref = work_id.0.to_string();
                    }
                    identity.revision = item.revision;
                    identity.lifecycle = item.lifecycle;
                }
            }
            UpdateOperation::Reject => {
                // Accepts both raw RejectRequiredChildReceipt (with nested
                // `child`) and the shaped agent_update_receipt payload.
                if let Ok(raw) =
                    serde_json::from_value::<crate::RejectRequiredChildReceipt>(receipt.clone())
                {
                    work_ref = raw.child.short_ref;
                    identity.revision = Some(raw.child.revision);
                    identity.lifecycle = Some(raw.child.lifecycle);
                    identity.parent_ref = Some(raw.parent_ref);
                    identity.required_child_waived = true;
                } else if let Ok(shaped) =
                    serde_json::from_value::<ShapedRejectIdentity>(receipt.clone())
                {
                    identity.revision = shaped.revision;
                    identity.lifecycle = shaped.lifecycle;
                    identity.parent_ref = shaped.parent_ref;
                    identity.required_child_waived = true;
                }
            }
            UpdateOperation::Block => {
                if let Ok(blocker) =
                    serde_json::from_value::<BlockerReceiptIdentity>(receipt.clone())
                {
                    identity.blocker = Some(crate::work_service::blocker_selector::encode(
                        &blocker.blocker_id,
                    ));
                }
            }
            UpdateOperation::Release => {
                if let Ok(release) =
                    serde_json::from_value::<ReleaseReceiptIdentity>(receipt.clone())
                {
                    identity.claim_id = Some(release.claim_id);
                    identity.claim_fence = Some(release.fence);
                    identity.waiver_recorded = release.waiver_recorded;
                }
            }
            UpdateOperation::Claim => {
                if let Ok(claim) = serde_json::from_value::<ClaimReceiptIdentity>(receipt.clone()) {
                    identity.claim_id = Some(claim.claim_id);
                    identity.claim_fence = Some(claim.fence);
                }
            }
            UpdateOperation::ClaimNextReady => {
                if let Ok(selection) =
                    serde_json::from_value::<crate::domain::NextReadyChildClaim>(receipt.clone())
                {
                    work_ref = selection.work_id.0.to_string();
                    identity.claim_id = Some(selection.claim.claim_id);
                    identity.claim_fence = Some(selection.claim.fence);
                } else if let Ok(claim) =
                    serde_json::from_value::<ClaimReceiptIdentity>(receipt.clone())
                {
                    identity.claim_id = Some(claim.claim_id);
                    identity.claim_fence = Some(claim.fence);
                }
            }
            UpdateOperation::WaiveRequiredChild => {
                if let Ok(waiver) = serde_json::from_value::<WaiverReceiptIdentity>(receipt.clone())
                {
                    identity.waived_child = waiver.work_id;
                    identity.waived_child_revision = waiver.work_revision;
                }
            }
            UpdateOperation::Reopen => {
                // `reopen_work` returns a `WorkRun`, whose `revision` is the
                // run's revision (1), not the work item's revision. Retain the
                // durable run identity instead.
                if let Ok(run) = serde_json::from_value::<ReopenReceiptIdentity>(receipt.clone()) {
                    identity.run_id = Some(run.run_id);
                    identity.generation = Some(run.generation);
                }
            }
            UpdateOperation::Revise
            | UpdateOperation::Unblock
            | UpdateOperation::Cancel
            | UpdateOperation::Supersede
            | UpdateOperation::AddPrerequisite
            | UpdateOperation::RemovePrerequisite => {
                if let Ok(item) = serde_json::from_value::<ItemReceiptIdentity>(receipt.clone()) {
                    if let Some(short_ref) = item.short_ref {
                        work_ref = short_ref;
                    }
                    identity.revision = item.revision;
                    identity.lifecycle = item.lifecycle;
                    if matches!(kind, UpdateOperation::Supersede) {
                        identity.superseded_by = item.superseded_by;
                    }
                }
            }
            UpdateOperation::Checkpoint => {
                identity.checkpoint = serde_json::from_value(receipt.clone()).ok();
            }
            UpdateOperation::Evidence => {
                identity.evidence = serde_json::from_value(receipt.clone()).ok();
            }
        }
        *slot = Some(Self {
            operation: kind.as_str().to_owned(),
            work_ref,
            detail: CommittedMutationDetail::Update(Box::new(identity)),
            phase: "response_projection",
            fallback: None,
        });
    }

    pub(super) fn from_update_result(slot: &mut Option<Self>, result: &WorkUpdateResult) {
        if let Some(kind) = UpdateOperation::parse(&result.operation) {
            Self::capture_update(slot, kind, &result.receipt.work_ref, &result.receipt.result);
        } else {
            *slot = Some(Self {
                operation: result.operation.clone(),
                work_ref: result.receipt.work_ref.clone(),
                detail: CommittedMutationDetail::Update(Box::default()),
                phase: "response_projection",
                fallback: None,
            });
        }
    }

    pub(super) fn update_identity_mut(
        slot: &mut Option<Self>,
    ) -> Option<&mut CommittedUpdateIdentity> {
        match slot.as_mut()?.detail {
            CommittedMutationDetail::Update(ref mut identity) => Some(identity.as_mut()),
            CommittedMutationDetail::NoteOrGate { .. } => None,
        }
    }

    pub(crate) fn set_cleared_blocker(slot: &mut Option<Self>, blocker_id: &str) {
        if let Some(committed) = slot.as_mut() {
            committed.attach_cleared_blocker(blocker_id);
        }
    }

    pub(super) fn set_fallback(slot: &mut Option<Self>, fallback: CommittedUpdateFallback) {
        if let Some(committed) = slot.as_mut() {
            committed.fallback = Some(fallback);
        }
    }

    pub(super) fn take_fallback(&mut self) -> Option<CommittedUpdateFallback> {
        self.fallback.take()
    }

    pub(super) fn needs_cleared_blocker(&self) -> bool {
        matches!(
            &self.detail,
            CommittedMutationDetail::Update(identity) if identity.cleared_blocker.is_none()
        )
    }

    pub(super) fn needs_waived_child(&self) -> bool {
        matches!(
            &self.detail,
            CommittedMutationDetail::Update(identity) if identity.waived_child.is_none()
        )
    }

    pub(super) fn attach_cleared_blocker(&mut self, blocker_id: &str) {
        if let CommittedMutationDetail::Update(ref mut identity) = self.detail {
            identity.cleared_blocker =
                Some(crate::work_service::blocker_selector::encode(blocker_id));
        }
    }

    pub(super) fn attach_waived_child(&mut self, child_id: WorkId, child_revision: i64) {
        if let CommittedMutationDetail::Update(ref mut identity) = self.detail {
            identity.waived_child = Some(child_id);
            if identity.waived_child_revision.is_none() {
                identity.waived_child_revision = Some(child_revision);
            }
        }
    }

    pub(super) fn set_work_ref(slot: &mut Option<Self>, work_ref: String) {
        if let Some(committed) = slot.as_mut() {
            committed.work_ref = work_ref;
        }
    }

    pub(crate) fn error_class(error: &StoreError) -> &'static str {
        match error {
            StoreError::WorkWriterAdmissionRefused { reason, .. } => reason.as_str(),
            other => crate::work_service::advisory_error_class(other),
        }
    }

    /// Formats the degraded committed-update payload and human summary line.
    pub(crate) fn update_response_parts(
        operation: &str,
        work_ref: &str,
        phase: &str,
        class: &str,
        update: &CommittedUpdateIdentity,
    ) -> (String, serde_json::Value, String) {
        let quoted = crate::shell::quote(work_ref);
        let readback = if let Some(evidence) = &update.evidence {
            format!("engram work show {quoted} --note {evidence}")
        } else {
            format!("engram work show {quoted}")
        };
        let mut value = serde_json::json!({
            "operation": operation,
            "work_ref": work_ref,
            "outcome": "committed",
            "response_unavailable": {"phase": phase, "error_class": class},
            "readback": readback,
        });
        if let Some(revision) = update.revision {
            value["revision"] = serde_json::json!(revision);
        }
        if let Some(lifecycle) = update.lifecycle {
            value["lifecycle"] = serde_json::json!(lifecycle);
        }
        if let Some(blocker) = &update.blocker {
            value["blocker"] = serde_json::json!(blocker);
        }
        if let Some(cleared_blocker) = &update.cleared_blocker {
            value["cleared_blocker"] = serde_json::json!(cleared_blocker);
        }
        if let Some(run_id) = &update.run_id {
            value["run_id"] = serde_json::json!(run_id);
        }
        if let Some(generation) = update.generation {
            value["generation"] = serde_json::json!(generation);
        }
        if let Some(claim_id) = &update.claim_id {
            value["claim_id"] = serde_json::json!(claim_id);
        }
        if let Some(claim_fence) = update.claim_fence {
            value["claim_fence"] = serde_json::json!(claim_fence);
        }
        if let Some(waiver_recorded) = update.waiver_recorded {
            value["waiver_recorded"] = serde_json::json!(waiver_recorded);
        }
        if let Some(parent_ref) = &update.parent_ref {
            value["parent_ref"] = serde_json::json!(parent_ref);
        }
        if update.required_child_waived {
            value["required_child_waived"] = serde_json::json!(true);
        }
        if let Some(superseded_by) = &update.superseded_by {
            value["superseded_by"] = serde_json::json!(superseded_by);
        }
        if let Some(waived_child) = &update.waived_child {
            value["waived_child"] = serde_json::json!(waived_child);
        }
        if let Some(waived_child_revision) = update.waived_child_revision {
            value["waived_child_revision"] = serde_json::json!(waived_child_revision);
        }
        if let Some(evidence) = &update.evidence {
            value["evidence"] = serde_json::json!(evidence);
        }
        if let Some(checkpoint) = &update.checkpoint {
            value["checkpoint"] = serde_json::json!(checkpoint);
        }
        let summary = if let Some(blocker) = &update.blocker {
            format!("{operation} committed on {work_ref} (blocker {blocker})")
        } else if let Some(cleared_blocker) = &update.cleared_blocker {
            if let Some(revision) = update.revision {
                format!(
                    "{operation} committed on {work_ref} (cleared blocker {cleared_blocker}, revision {revision})"
                )
            } else {
                format!("{operation} committed on {work_ref} (cleared blocker {cleared_blocker})")
            }
        } else if let (Some(run_id), Some(generation)) = (&update.run_id, update.generation) {
            format!(
                "{operation} committed on {work_ref} (run {}, generation {generation})",
                run_id.0
            )
        } else if let (Some(claim_id), Some(claim_fence)) = (&update.claim_id, update.claim_fence) {
            format!(
                "{operation} committed on {work_ref} (claim {}, fence {claim_fence})",
                claim_id.0
            )
        } else if let (Some(waived_child), Some(waived_child_revision)) =
            (&update.waived_child, update.waived_child_revision)
        {
            format!(
                "{operation} committed on {work_ref} (waived child {} at revision {waived_child_revision})",
                waived_child.0
            )
        } else if let Some(revision) = update.revision {
            if let Some(parent_ref) = &update.parent_ref {
                format!(
                    "{operation} committed on {work_ref} (revision {revision}; parent {parent_ref} waiver recorded)"
                )
            } else {
                format!("{operation} committed on {work_ref} (revision {revision})")
            }
        } else if let Some(evidence) = &update.evidence {
            format!("{operation} committed on {work_ref}: {evidence}")
        } else if let Some(checkpoint) = &update.checkpoint {
            format!("{operation} committed on {work_ref}: {checkpoint}")
        } else {
            format!("{operation} committed on {work_ref}")
        };
        (readback, value, summary)
    }

    /// Formats the degraded committed JSON payload for `engram work core update`.
    pub(super) fn into_core_update_json(self, error: &StoreError) -> Option<serde_json::Value> {
        let CommittedMutationDetail::Update(update) = self.detail else {
            return None;
        };
        let class = Self::error_class(error);
        let (readback, mut value, _) = Self::update_response_parts(
            &self.operation,
            &self.work_ref,
            self.phase,
            class,
            &update,
        );
        value["reminders"] = serde_json::json!([UPDATE_COMMITTED_REMINDER]);
        value["next"] = serde_json::json!([readback]);
        Some(value)
    }
}

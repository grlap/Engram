//! First-class local work graph persistence.

#![allow(
    clippy::too_many_lines,
    reason = "work lifecycle transactions stay contiguous so their atomic invariants remain auditable"
)]

mod acceptance_evaluation;
pub(in crate::storage) use acceptance_evaluation::read_named_root_sighting_on;
pub use acceptance_evaluation::{
    AcceptanceEvaluationReadiness, AcceptanceEvaluationReceipt, AcceptanceEvaluationStatus,
};
pub(crate) use acceptance_evaluation::{AssessedAcceptanceEvaluation, SourceObservationRecord};
pub(crate) use acceptance_evaluation::{
    AttemptIdentity, attempt_identity as acceptance_attempt_identity,
};
pub(crate) use acceptance_evaluation::{
    is_transient_busy as is_transient_busy_error, validate_evaluation_metadata,
    validate_evaluation_verdicts,
};
#[cfg(test)]
pub(crate) use acceptance_evaluation::{
    with_after_measurement_hook, with_preflight_read_error_hook, with_replay_probe_error_hook,
};
mod binding_read;
pub(crate) use binding_read::BindingReadRequest;
pub(in crate::storage) use binding_read::read_acceptance_bindings_on;
mod child_resolution;
pub(crate) use child_resolution::RequiredChildSuccessor;
mod completion;
pub use completion::RecordedLanding;
pub(crate) use completion::{
    AssessmentBoundary, RecordedObligationEnd, VerificationAssessment,
    VerificationObligationAssessment, criteria_without_evidence_link,
    unlinked_criteria_owe_bound_check,
};
mod discovery;
mod execution;
mod feed_tasks;
mod feeds;
mod focus_journal;
pub(in crate::storage) use feeds::{
    SOURCE_CHANGED_SQL, SOURCE_RECORD_SQL, append_named_root_binding_on,
};
pub(crate) use focus_journal::{
    FOCUS_CHANGE_RESERVE, FocusBinding, FocusChange, FocusJournal,
    MAX_DISCLOSED_WORKSPACE_JSON_BYTES, owned_control_work_binding,
};
mod import;
mod integrity;
pub(crate) use import::validate_input as validate_work_import_input;
pub(in crate::storage) use import::{
    native_source_notices_on, validate_restored_source_notices_on,
};
pub(in crate::storage) mod note_index;
mod notes;
pub(crate) use notes::validate_criterion_evidence_locator;
mod observation;
mod open_participation;
mod planning;
pub(in crate::storage) use planning::persist_operation_result;
#[cfg(test)]
pub(crate) use planning::plan_validations;
pub(in crate::storage) use planning::validate_control_work_binding_in_scope;
pub(crate) use planning::validate_work_plan;
pub(crate) use planning::{
    DraftPrerequisiteEdge, RootDraftShape, claim_expiry, normalize_acceptance, normalize_note_text,
    normalize_text, validate_decomposition_drafts, validate_revision_patch, validate_root_draft,
};
mod query;
#[cfg(test)]
pub(in crate::storage) use query::RESTORED_RECORD_DECODES;
pub(crate) use query::{
    CHILD_REQUIREMENT_NEEDS_PARENT_REFUSAL, ListingExpectation, WorkNoteSearchMatch,
};
pub(in crate::storage) use query::{
    RestoredEpisodeStats, VerifiedDurableEpisodeBounds, backfill_completion_episode_bounds_on,
    next_restored_episode_stats, resolve_work_ref_on, upsert_durable_restored_episode_bounds,
};
mod receipts;
mod record_windows;
mod sealed_source;
pub(crate) use sealed_source::{SealedSourceBasis, SealedSourceDiagnostic, SealedSourceFact};
mod served_root;
pub(crate) use served_root::ServedNamedRoot;
pub(crate) mod refusal_labels;
mod verification_read;
pub(crate) use verification_read::VerificationReadRequest;
pub(in crate::storage) use verification_read::read_acceptance_verifications_on;
#[cfg(test)]
pub(crate) mod cost;
mod root_read;
mod root_state;
pub(crate) use root_read::RootReadScope;
mod schema;
pub(crate) mod search_budget;
mod session;
mod writer_admission;
pub(crate) use session::PendingWorkProtocolAttempt;
#[cfg(test)]
pub(crate) use session::before_refused_retirement;
pub(in crate::storage) use session::register_process_default_in_write;
pub(crate) use writer_admission::WriterAdmissionWindow;
#[cfg(test)]
pub(crate) use writer_admission::advance_writer_admission_window;
pub(crate) use writer_admission::begin_immediate;
#[cfg(test)]
pub(crate) use writer_admission::classify_begin_immediate_error;
#[cfg(test)]
pub(crate) use writer_admission::last_writer_admission_allowance;
#[cfg(test)]
pub(crate) use writer_admission::last_writer_admission_native_busy_timeout;
#[cfg(test)]
pub(crate) use writer_admission::with_frozen_writer_admission_policy;
#[cfg(test)]
pub(crate) use writer_admission::with_writer_admission_test_policy;
#[cfg(test)]
pub(crate) use writer_admission::with_writer_commit_hook;
#[cfg(test)]
pub(crate) use writer_admission::with_writer_settle_hook;
#[cfg(test)]
pub(crate) use writer_admission::writer_admission_acquisitions;
pub use writer_admission::{WorkWriterAdmissionPhase, WorkWriterAdmissionReason};
pub(crate) use writer_admission::{
    deadline_passed_for, is_expired_phase_error, map_expired_phase_error,
};
mod status;
pub(in crate::storage) mod task_sync;
pub(crate) use status::SelectedStatusNote;
mod unadmitted;
pub(in crate::storage::work) use unadmitted::verify_unadmitted_observations_for_runs;
pub(in crate::storage) use unadmitted::{
    UNADMITTED_OBSERVATION_KIND, append_unadmitted_observation_on, check_root_basis_on,
    check_sighting_matches_root_basis_on, check_source_root_at_cut_on, historical_claim_epoch_on,
    unadmitted_observation_is_consistent_on,
};
mod verification_bind;
mod verification_producer;
pub(in crate::storage) use verification_producer::load_verification_producer_on;
pub(in crate::storage) mod registered_commit_currency;
mod registered_verification;
pub(in crate::storage) use registered_verification::record_registered_verification_on;
#[cfg(test)]
pub(in crate::storage) use registered_verification::seed_historical_registered_verification_on;
mod remote_verification;
#[cfg(test)]
pub(in crate::storage) use remote_verification::seed_historical_remote_verification_on;
pub(in crate::storage) use remote_verification::{
    record_remote_verification_on, retained_remote_association_matches_on,
};
#[cfg(test)]
pub(crate) use verification_bind::bound_assessment_fixture;
pub(in crate::storage) use verification_bind::bound_receipt_matches_on;

pub(crate) use discovery::{DISCOVERY_ROWS, WorkDiscoveryRow};

#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
pub(crate) mod exchange_fixture;
#[cfg(test)]
pub(super) mod test_support;

#[cfg(test)]
use std::cell::Cell;
#[cfg(test)]
use std::collections::HashMap;

use chrono::{DateTime, Utc};
#[cfg(test)]
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::{BeginGateWorkProtocolAttempt, BeginWorkProtocolAttempt, SqliteStore, StoreError};
use crate::{
    CanonicalObject, ObjectId,
    domain::{
        ActorContext, CompletionSeal, FeedPosition, RootExecution, SCHEMA_VERSION, SessionId,
        WorkBlocker, WorkClaim, WorkClaimId, WorkCompletionRecovery, WorkCompletionRecoveryCause,
        WorkEvent, WorkEvidenceKind, WorkFeedEntry, WorkHandoffOffer, WorkId, WorkItem,
        WorkObligation, WorkObligationId, WorkObligationResolutionEvent, WorkObligationState,
        WorkPrerequisiteState, WorkRun, WorkRunId, WorkTransition,
    },
    schema::WORK_SCHEMA_VERSION as CURRENT_WORK_SCHEMA_VERSION,
};

#[cfg(test)]
use crate::{
    domain::{
        AcceptWorkHandoffRequest, AcceptanceResult, AddWorkBlockerRequest,
        ChangeWorkPrerequisiteRequest, ChildRequirement, ClaimWorkRequest, ClearWorkBlockerRequest,
        ControlWorkBinding, DEFAULT_WORK_CLAIM_TTL_SECONDS, DecomposeWorkRequest,
        DisposeWorkRequest, ExecutionObservation, FeedId, OfferWorkHandoffRequest,
        RecordGateEvidenceRequest, ReleaseWorkRequest, ReviseWorkRequest, WorkAvailability,
        WorkDependencyRef, WorkDisposition, WorkOrigin, WorkReadinessReason,
    },
    memory::Redactor,
};

pub(crate) use notes::{
    AMBIGUOUS_LOCATOR_REFUSAL, CHECKPOINT_LOCATOR_REFUSAL, FOREIGN_LOCATOR_REFUSAL,
    HISTORY_LOCATOR_REFUSAL, VerificationFacts, WorkNoteRecord,
};
pub(in crate::storage) use observation::observations_on;
pub(crate) use record_windows::*;

const MAX_WORK_TTL_SECONDS: i64 = 86_400;
const MAX_WORK_SOURCE_SNAPSHOT_BYTES: usize = 128 * 1_024;
pub(in crate::storage) const MAX_WORK_DEPTH: u32 = 4;
pub(in crate::storage) const MAX_OPEN_WORK_DESCENDANTS: u32 = 255;
pub(in crate::storage) const MAX_CHILDREN_PER_DECOMPOSITION: usize = 16;
/// The most prerequisites one item may take through a planning route: as many
/// as one plan may declare edges, so every legal plan's fan-in fits and the
/// two bounds cannot drift. Every retained edge counts, a completed
/// prerequisite's included. The bound caps the prerequisite-id part of an
/// item's relation basis and fingerprint at this many ids, nothing more: the
/// basis also carries the item's active blockers, which it does not bound,
/// and rows an older build or a graph restore admitted above it are read as
/// stored and only stop growing.
pub(in crate::storage) const MAX_WORK_PREREQUISITES_PER_ITEM: usize =
    crate::domain::MAX_WORK_PLAN_EDGES;

fn prerequisite_limit() -> usize {
    #[cfg(test)]
    {
        TEST_PREREQUISITE_LIMIT.get()
    }
    #[cfg(not(test))]
    {
        MAX_WORK_PREREQUISITES_PER_ITEM
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_PREREQUISITE_LIMIT: std::cell::Cell<usize> = const {
        std::cell::Cell::new(MAX_WORK_PREREQUISITES_PER_ITEM)
    };
}

#[cfg(test)]
fn with_prerequisite_limit<T>(limit: usize, test: impl FnOnce() -> T) -> T {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PREREQUISITE_LIMIT.set(self.0);
        }
    }
    let _restore = Restore(TEST_PREREQUISITE_LIMIT.replace(limit));
    test()
}

/// Provenance source a detach puts on the successor it creates.
pub(in crate::storage) const DETACH_PROVENANCE_SOURCE: &str = "work_detach";

// A checkpoint acknowledges the run feed immediately before its own object and
// its matching checkpoint event are appended.
const CHECKPOINT_APPEND_COUNT: i64 = 2;
const MAX_OPEN_COMPLETION_OBLIGATIONS: usize = 16;
const MAX_COMPLETION_ENVIRONMENT_EVIDENCE: usize = 64;

pub(in crate::storage) fn encode_state_for_restore<T: Serialize>(
    value: T,
) -> Result<String, super::StoreError> {
    planning::encode_state(value)
}

pub(in crate::storage) fn load_work_item_projection_for_restore(
    connection: &rusqlite::Connection,
    work_id: WorkId,
) -> Result<WorkItem, super::StoreError> {
    query::load_work_item_projection(connection, work_id)
}

pub(in crate::storage) fn refresh_work_catalog_for_restore(
    connection: &rusqlite::Connection,
    item: &WorkItem,
) -> Result<(), super::StoreError> {
    planning::refresh_work_catalog_projection(connection, item)
}

pub(in crate::storage) fn initialize_work_catalog_for_restore(
    connection: &rusqlite::Connection,
    item: &WorkItem,
) -> Result<(), super::StoreError> {
    planning::initialize_work_catalog_projection(connection, item)
}

#[cfg(test)]
pub(crate) fn take_work_catalog_fts_delete_statements() -> usize {
    planning::take_work_catalog_fts_delete_statements()
}

pub(in crate::storage) fn validate_work_source_snapshot_for_restore(
    snapshot: &crate::WorkSourceSnapshot,
) -> Result<(), super::StoreError> {
    feeds::validate_work_source_snapshot_shape(snapshot)
}

#[derive(Clone, Copy)]
pub(crate) struct StageWorkSessionDelivery<'a> {
    pub expected_confirmed_through: i64,
    pub expected_focused_work_id: Option<WorkId>,
    pub delivered_through: i64,
    pub delivered_entries: &'a [WorkFeedEntry],
    /// The page, frozen as canonical bytes.
    pub delivery_payload: &'a [u8],
    pub now: DateTime<Utc>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EvidenceProjectionRow {
    work_id: String,
    run_id: String,
    evidence_kind: String,
    workspace_id: Option<String>,
    source_revision: Option<String>,
    producer_session_id: Option<String>,
    producer_observation_id: Option<String>,
    check_fingerprint: Option<String>,
    verification_result: Option<String>,
    observed_at_ms: Option<i64>,
    environment_fingerprint: Option<String>,
    environment_evidence_id: Option<String>,
    components_json: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
struct ObligationProjectionRow {
    obligation_id: String,
    definition_id: String,
    project_id: String,
    root_execution_id: String,
    root_id: String,
    work_id: String,
    run_id: String,
    work_revision: i64,
    rule_set_id: String,
    rule_id: String,
    rule_version: i64,
    triggering_observation_id: String,
    trigger_position: i64,
    check_kind: String,
    check_fingerprint: Option<String>,
    state: String,
    resolution_id: Option<String>,
    resolution_kind: Option<String>,
    evidence_id: Option<String>,
    opened_at_ms: i64,
    resolved_at_ms: Option<i64>,
}

#[derive(Serialize)]
struct WorkObligationWaiverFingerprint<'a> {
    obligation_id: WorkObligationId,
    expected_definition: &'a ObjectId,
    waived_by: &'a str,
    reason: &'a str,
    actor: &'a crate::domain::ActorContext,
    idempotency_key: &'a str,
}

#[derive(Clone, Debug, Serialize)]
struct WorkRelationBasis {
    schema_version: u16,
    prerequisite_ids: Vec<WorkId>,
    active_blockers: Vec<WorkRelationBlockerBasis>,
}

#[derive(Clone, Debug, Serialize)]
struct WorkRelationBlockerBasis {
    blocker_id: String,
    blocker_hash: ObjectId,
}

#[derive(Clone, Debug)]
struct WorkEventDraft {
    schema_version: u16,
    project_id: crate::domain::ProjectId,
    root_id: WorkId,
    work_id: WorkId,
    run_id: Option<WorkRunId>,
    revision: i64,
    work: WorkItem,
    run: Option<WorkRun>,
    root_execution: Option<RootExecution>,
    claim: Option<WorkClaim>,
    handoff_offer: Option<WorkHandoffOffer>,
    blocker: Option<WorkBlocker>,
    transition: WorkTransition,
    actor: crate::domain::ActorContext,
    created_at: DateTime<Utc>,
}

impl WorkEventDraft {
    fn finalize(
        self,
        relation_fingerprint: ObjectId,
        root_execution: Option<crate::domain::RootExecutionRef>,
    ) -> WorkEvent {
        WorkEvent {
            schema_version: self.schema_version,
            project_id: self.project_id,
            root_id: self.root_id,
            work_id: self.work_id,
            run_id: self.run_id,
            revision: self.revision,
            work: self.work,
            run: self.run,
            root_execution,
            claim: self.claim,
            handoff_offer: self.handoff_offer,
            blocker: self.blocker,
            relation_fingerprint,
            transition: self.transition,
            actor: self.actor,
            created_at: self.created_at,
        }
    }
}

#[cfg(test)]
impl WorkEventDraft {
    fn with_root_state(event: &WorkEvent, root_execution: Option<RootExecution>) -> Self {
        Self {
            schema_version: event.schema_version,
            project_id: event.project_id.clone(),
            root_id: event.root_id,
            work_id: event.work_id,
            run_id: event.run_id,
            revision: event.revision,
            work: event.work.clone(),
            run: event.run.clone(),
            root_execution,
            claim: event.claim.clone(),
            handoff_offer: event.handoff_offer.clone(),
            blocker: event.blocker.clone(),
            transition: event.transition.clone(),
            actor: event.actor.clone(),
            created_at: event.created_at,
        }
    }
}

fn empty_work_relation_basis() -> WorkRelationBasis {
    WorkRelationBasis {
        schema_version: SCHEMA_VERSION,
        prerequisite_ids: Vec::new(),
        active_blockers: Vec::new(),
    }
}

/// An immutable obligation decoded from its record, with the durable
/// terminal-state projection that must agree with it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkObligationRecord {
    pub definition_id: ObjectId,
    pub obligation: WorkObligation,
    pub state: WorkObligationState,
    pub resolution_id: Option<ObjectId>,
    pub resolution: Option<WorkObligationResolutionEvent>,
    pub resolution_position: Option<FeedPosition>,
}

/// What completion would do with an open obligation at the current claim's
/// named-root cut. This is read guidance, never authority to waive it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkObligationCompletionAction {
    DoneWaives,
    DoneDisplaces,
    CheckOrWaiver,
    NameRootCheckOrWaiver,
    WaiverOnly,
}

/// Evidence selection basis used to choose a bounded focus page. The loader
/// decodes these fields from the evidence record and rejects any disagreement
/// with the durable run projection before selection. `run_position` is the
/// record's dense position in its run-execution feed, which orders the page
/// newest first; it is read for selection only and never stored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkEvidenceProjectionSummary {
    pub hash: ObjectId,
    pub kind: WorkEvidenceKind,
    pub environment: Option<ObjectId>,
    pub run_position: i64,
}

struct StoredWorkEvidenceSelectionRow {
    hash: String,
    projected_work: String,
    projected_run: String,
    projected_kind: String,
    projected_environment: Option<String>,
    object_kind: Option<String>,
    canonical_json: Option<Vec<u8>>,
    run_position: Option<i64>,
}

#[cfg(test)]
thread_local! {
    static WORK_EVENT_DECODE_COUNT: Cell<usize> = const { Cell::new(0) };
    static WORK_ITEM_PROJECTION_DECODE_COUNT: Cell<usize> = const { Cell::new(0) };
    static WORK_CATALOG_COUNT_QUERIES: Cell<usize> = const { Cell::new(0) };
    static WORK_CATALOG_CLASSIFIED_QUERIES: Cell<usize> = const { Cell::new(0) };
    static WORK_CATALOG_EXPIRY_QUERIES: Cell<usize> = const { Cell::new(0) };
    static DOCTOR_FINISHED_RUN_CUT_READS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_doctor_finished_run_cut_reads() {
    DOCTOR_FINISHED_RUN_CUT_READS.with(|count| count.set(0));
}

/// How many times doctor's source-change obligation check read a finished
/// run's completion cut since the last reset.
#[cfg(test)]
pub(crate) fn doctor_finished_run_cut_reads() -> usize {
    DOCTOR_FINISHED_RUN_CUT_READS.with(Cell::get)
}

#[cfg(test)]
impl SqliteStore {
    /// The id under which a run's completion seal is stored.
    pub(crate) fn stored_seal_id(&self, seal: &CompletionSeal) -> ObjectId {
        self.get_work_run(seal.run_id)
            .expect("sealed run")
            .completion_seal
            .expect("a sealed run records its completion seal")
    }
}

#[cfg(test)]
pub(crate) fn reset_work_catalog_count_queries() {
    WORK_CATALOG_COUNT_QUERIES.with(|count| count.set(0));
    WORK_CATALOG_CLASSIFIED_QUERIES.with(|count| count.set(0));
    WORK_CATALOG_EXPIRY_QUERIES.with(|count| count.set(0));
}

/// How many times the classified catalog query ran since the last reset:
/// once for a listing's membership pass, once for its page.
#[cfg(test)]
pub(crate) fn work_catalog_classified_queries() -> usize {
    WORK_CATALOG_CLASSIFIED_QUERIES.with(Cell::get)
}

/// How many times the project-wide expiry query behind a read cut ran since
/// the last reset.
#[cfg(test)]
pub(crate) fn work_catalog_expiry_queries() -> usize {
    WORK_CATALOG_EXPIRY_QUERIES.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn work_catalog_count_queries() -> usize {
    WORK_CATALOG_COUNT_QUERIES.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_work_event_decode_count() {
    WORK_EVENT_DECODE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn work_event_decode_count() -> usize {
    WORK_EVENT_DECODE_COUNT.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_work_item_projection_decode_count() {
    WORK_ITEM_PROJECTION_DECODE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn work_item_projection_decode_count() -> usize {
    WORK_ITEM_PROJECTION_DECODE_COUNT.with(Cell::get)
}

#[cfg(test)]
pub(super) use completion::append_control_execution_observation_on;
pub(super) use completion::append_control_verification_evidence_on;
pub(crate) use completion::normalize_completion_acceptance_shape;
#[cfg(test)]
pub(super) use feeds::append_fixture_memory_to_work_feeds;
pub(crate) use feeds::checkpoint_run_feed_end;
#[cfg(test)]
pub(super) use feeds::load_control_execution_observation_on;
pub(super) use feeds::{
    current_run_feed_cut_on, latest_named_root_event_on, latest_named_root_event_record_on,
    load_typed_work_object, named_root_state_on,
};
#[cfg(test)]
use planning::persist_work_item;
pub(super) use planning::validate_control_work_binding_on;
#[cfg(test)]
use query::feed_parts;
pub(super) use query::{
    canonical_work_events_for_item, load_active_blocker_projections,
    load_prerequisite_projection_ids, load_work_claim_optional, load_work_item, load_work_run,
    on_one_snapshot, verified_work_identity,
};
pub(super) use schema::{
    create_schema_on, is_rebuildable_schema_object, is_rebuilt_projection_table,
    owns_schema_object, preflight_schema, preflight_schema_with_comparison,
    repair_rebuildable_schema_on, require_work_projections, require_work_schema_version,
    schema_version, validate_existing_schema_on,
};
pub(in crate::storage) use unadmitted::{
    decide_accounting_on, open_unadmitted_obligations_on, opened_obligations_of_on,
};

#[derive(Debug)]
pub(crate) struct WorkProtocolAttempt {
    pub(crate) result: Option<serde_json::Value>,
    pub(crate) basis_matches: bool,
    pub(crate) basis: Option<serde_json::Value>,
}

#[derive(Debug)]
pub(crate) struct GateWorkProtocolAttempt {
    pub(crate) evidence: ObjectId,
    pub(crate) idempotency_key: String,
    pub(crate) result: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct WorkNoteCapture {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) non_holder: bool,
    pub(crate) evidence: ObjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) checkpoint: Option<ObjectId>,
}

pub(crate) struct WorkPrerequisitePage {
    pub(crate) items: Vec<(WorkItem, WorkPrerequisiteState)>,
    /// Omitted dead, pending, and satisfied entries, in that order.
    pub(crate) omitted_by_state: [usize; 3],
}

#[derive(Serialize)]
struct GateWorkProtocolIntent<'a> {
    schema_version: u16,
    project_id: &'a crate::domain::ProjectId,
    session_id: &'a SessionId,
    actor: &'a ActorContext,
    work_id: WorkId,
    run_id: WorkRunId,
    claim_id: WorkClaimId,
    claim_fence: i64,
    name: &'a str,
    failed: &'a [String],
    refs: &'a [String],
    previous: Option<&'a ObjectId>,
}

#[derive(Clone, Debug)]
pub(crate) enum CompleteWorkStorageResult {
    Completed(Box<CompletionSeal>),
    Recovery(CompletionRecoverySnapshot),
}

#[derive(Clone, Debug)]
pub(crate) struct CompletionRecoverySnapshot {
    pub(crate) recovery: WorkCompletionRecovery,
    pub(crate) obligations: Vec<WorkObligationRecord>,
    /// Advisory successor context from the same refusal read cut; never persisted.
    pub(crate) required_child_successor: Option<Box<RequiredChildSuccessor>>,
}

#[cfg(test)]
pub(crate) use acceptance_evaluation::{
    AdmissionTransportFixture, SealedSourceTransportFixture, SourceRecoveryTransportFixture,
    admission_transport_fixture, long_declared_source, sealed_source_transport_fixture,
    source_recovery_transport_fixture,
};

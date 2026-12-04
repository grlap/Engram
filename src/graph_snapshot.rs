//! Deterministic work-graph recovery snapshots.
//!
//! The snapshot is a planning-and-history artifact, not canonical-object
//! interchange and not execution recovery. SQLite assembles the body from one
//! read transaction; this module owns the substrate-neutral file vocabulary.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ActorContext, CanonicalObject, ChildRequirement, GateEvidenceRecord, ObjectId, ProjectId,
    Sensitivity, WorkBlockerKind, WorkEvidenceKind, WorkId, WorkItem, WorkItemKind, WorkLifecycle,
    WorkOrigin, WorkSourceSnapshot, storage::StoreError,
};

mod container;
pub(crate) mod json_input;

/// Current pre-release work-graph snapshot schema.
pub const WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION: u16 = 1;

pub(crate) fn shared_completion_proof_links(reason: &str) -> Option<(ObjectId, ObjectId)> {
    let (previous, planning) = reason.split_once(' ')?;
    Some((
        ObjectId::from_stored(previous.to_owned())?,
        ObjectId::from_stored(planning.to_owned())?,
    ))
}

/// Work-feed and project-memory heads captured by one snapshot transaction.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotCut {
    pub work_feed: i64,
    pub project_memory: i64,
}

/// Placeholder counts retained by section rather than hidden as absence.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotRedactedCounts {
    pub items: usize,
    pub blockers: usize,
    pub sources: usize,
    pub records: usize,
    /// Memory keys with at least one redacted version, not version/body count.
    pub memories: usize,
}

/// Exact row counts mirrored into the snapshot manifest.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotSectionCounts {
    pub items: usize,
    pub blockers: usize,
    pub sources: usize,
    pub records: usize,
    pub memories: usize,
}

/// Summary fields that the body and manifest must carry verbatim.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotSummary {
    pub schema_version: u16,
    pub format_fingerprint: ObjectId,
    pub project_id: ProjectId,
    pub as_of: WorkGraphSnapshotCut,
    pub widened: bool,
    pub widening_reason: Option<String>,
    pub redacted: WorkGraphSnapshotRedactedCounts,
    /// Present secret-ref bodies, including live keys' historical versions.
    pub secret_ref_bodies: usize,
    pub redactor_status: String,
    pub section_counts: WorkGraphSnapshotSectionCounts,
}

/// One planning item with execution authority deliberately removed.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<String>,
    pub work_id: WorkId,
    #[serde(rename = "ref")]
    pub short_ref: String,
    pub root_id: WorkId,
    pub parent_id: Option<WorkId>,
    pub child_requirement: ChildRequirement,
    pub title: String,
    pub outcome: String,
    pub acceptance: Vec<String>,
    pub kind: WorkItemKind,
    pub priority: i32,
    pub labels: Vec<String>,
    pub origin: WorkOrigin,
    pub source_snapshot_id: Option<ObjectId>,
    pub lifecycle: WorkLifecycle,
    pub prerequisites: Vec<WorkId>,
    pub superseded_by: Option<WorkId>,
    pub assigned_to: Option<String>,
    pub deferred_until: Option<DateTime<Utc>>,
    /// The acceptance-evaluation mode the task pins; restored verbatim so a
    /// transfer never silently widens which evaluator may accept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation_mode: Option<crate::domain::AcceptanceEvaluationMode>,
    pub disposal_reason: Option<String>,
}

pub(crate) fn restored_item_basis_matches(
    snapshot: &WorkGraphSnapshotItem,
    project_id: &ProjectId,
    item: &WorkItem,
) -> bool {
    &item.project_id == project_id
        && item.external_ref == snapshot.external_ref
        && item.work_id == snapshot.work_id
        && item.short_ref == snapshot.short_ref
        && item.root_id == snapshot.root_id
        && item.parent_id == snapshot.parent_id
        && item.child_requirement == snapshot.child_requirement
        && item.title == snapshot.title
        && item.outcome == snapshot.outcome
        && item.acceptance == snapshot.acceptance
        && item.kind == snapshot.kind
        && item.priority == snapshot.priority
        && item.labels == snapshot.labels
        && item.origin == snapshot.origin
        && item.source_snapshot_id == snapshot.source_snapshot_id
        && item.evaluation_mode == snapshot.evaluation_mode
        && item.lifecycle == snapshot.lifecycle
        && item.superseded_by == snapshot.superseded_by
        && item.assigned_to == snapshot.assigned_to
        && item.deferred_until == snapshot.deferred_until
        && item.restored
        && item.revision == 1
        && item.active_run_id.is_none()
}

/// One active planning blocker.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotBlocker {
    pub work_id: WorkId,
    pub blocker_id: String,
    pub kind: WorkBlockerKind,
    pub detail: String,
    pub created_by: ActorContext,
    pub created_at: DateTime<Utc>,
}

/// A cited source object retained as its verified canonical JSON value.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotSource {
    pub hash: ObjectId,
    pub canonical_json: Value,
}

/// Gate details carried by a native history note without evidence authority.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotGate {
    pub name: String,
    pub passed: bool,
    pub failed: Vec<String>,
    pub evidence_ref: Option<String>,
}

/// One note-like evidence summary in a native history layer.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotNote {
    pub evidence_kind: WorkEvidenceKind,
    pub summary: String,
    pub refs: Vec<String>,
    pub gate: Option<WorkGraphSnapshotGate>,
    pub actor: ActorContext,
    pub recorded_at: DateTime<Utc>,
}

/// Compact audited transition stripped of live execution authority.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotEvent {
    pub kind: String,
    pub work_revision: i64,
    pub occurred_at: DateTime<Utc>,
    pub reason: Option<String>,
    pub lifecycle: Option<WorkLifecycle>,
    pub related_work_id: Option<WorkId>,
    pub related_work_revision: Option<i64>,
    pub actor: ActorContext,
    /// True only when this checkpoint/handoff event directly references a
    /// completion seal's checkpoint in the exporting store.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub completion_checkpoint: bool,
    /// Inert 0-based episode ordinal linking a completion checkpoint or shared
    /// completion text marker to its exact completion episode without carrying
    /// private seal or run identifiers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_episode: Option<usize>,
}

/// Human completion proof retained in a history layer, never as a seal.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotCompletion {
    pub summary: String,
    pub completed_at: DateTime<Utc>,
    pub actor: ActorContext,
    /// True when this layer carries a shared task-sync text correction rather
    /// than a distinct completion episode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_text_revision: bool,
    /// Inert 0-based episode ordinal linking this completion proof to its
    /// exact episode across graph transfers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_episode: Option<usize>,
}

/// History payload that is safe to recreate as one inert restored record.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotHistory {
    /// Inert source divergence history, never imported execution authority.
    pub source_notices: Vec<crate::domain::WorkSourceNotice>,
    pub notes: Vec<WorkGraphSnapshotNote>,
    pub events: Vec<WorkGraphSnapshotEvent>,
    pub completion: Option<WorkGraphSnapshotCompletion>,
}

/// One ordered history generation for an item.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkGraphSnapshotRecordPayload {
    /// An inherited restored record, carried verbatim: `graph load` keeps
    /// its record id and separately checks that its canonical bytes are
    /// exactly what its typed shape freezes to.
    Restored {
        object_id: ObjectId,
        canonical_json: Value,
    },
    /// A layer of the exporting store's own history; `graph load` mints a
    /// fresh record id for the restored record it builds from it.
    Native {
        history: Box<WorkGraphSnapshotHistory>,
    },
}

/// A history layer ordered by item short ref and generation index.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
pub struct WorkGraphSnapshotRecord {
    pub work_id: WorkId,
    pub generation_index: usize,
    #[serde(flatten)]
    pub payload: WorkGraphSnapshotRecordPayload,
}

/// Immutable, inert history layer recreated by `graph load`.
///
/// The record deliberately carries no run, claim, feed, or completion-seal
/// identity. Its record id is a stored identity, never derived from its
/// content: an inherited record keeps the id it was restored under, and a
/// native layer's id is minted at load. Its canonical bytes carry the
/// project, planning item, relation cut, generation, and history
/// independently of the importing store, and are compared separately.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestoredRecord {
    pub schema_version: u16,
    pub project_id: ProjectId,
    pub work_id: WorkId,
    pub generation_index: usize,
    pub item: WorkGraphSnapshotItem,
    pub relations: RestoredRelationBasis,
    pub history: WorkGraphSnapshotHistory,
}

/// Maximum portable 0-based completion episode ordinal admitted in graph
/// snapshots and restored completion history. Bounded to `i32::MAX` so
/// cross-platform serialization and checked `max + 1` allocation never wrap.
pub const MAX_COMPLETION_EPISODE_ORDINAL: usize = i32::MAX as usize;

/// Later text for the same completion is shared planning, with no recorded editor.
pub(crate) fn is_shared_completion_revision_layer(record: &RestoredRecord) -> bool {
    record
        .history
        .completion
        .as_ref()
        .is_some_and(|completion| completion.shared_text_revision)
        || record
            .history
            .events
            .iter()
            .any(|event| event.kind == "shared_completion_proof")
}

/// Later text for the same completion is shared planning, with no recorded editor.
pub(crate) fn shared_completion_revision_layers(records: &[RestoredRecord]) -> Vec<bool> {
    records
        .iter()
        .map(is_shared_completion_revision_layer)
        .collect()
}

/// Later terminal notice/late-note layers carry their predecessor's disposal
/// proof without recording another transition. Select those exact copies once
/// for both history readers, while leaving canonical members and indices intact.
/// Equality includes the entire event, not just its reason or rendered text.
pub(crate) fn carried_disposal_layers(records: &[RestoredRecord]) -> Vec<bool> {
    let mut previous = None;
    records
        .iter()
        .map(|record| {
            let event = record.history.events.last();
            let carried = matches!(
                record.item.lifecycle,
                WorkLifecycle::Cancelled | WorkLifecycle::Superseded
            ) && record.history.events.len() == 1
                && event.is_some_and(|event| {
                    event.kind == "disposed" && previous == Some((record.work_id, event))
                });
            if let Some(event) = event {
                previous = Some((record.work_id, event));
            }
            carried
        })
        .collect()
}

/// Planning relation cut bound into one inert restored history generation.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestoredRelationBasis {
    pub prerequisites: Vec<WorkId>,
    pub blockers: Vec<WorkGraphSnapshotBlocker>,
}

/// One attributed late finding whose immutable authority basis is a restored
/// completion record rather than a native run or completion seal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestoredWorkEvidence {
    pub schema_version: u16,
    pub work_id: WorkId,
    pub restored_record: ObjectId,
    pub sequence: i64,
    pub summary: String,
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateEvidenceRecord>,
    pub actor: ActorContext,
    pub created_at: DateTime<Utc>,
}

/// Typed text that is either present or retained as an inert placeholder.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkGraphSnapshotText {
    Present { value: String },
    Redacted { sensitivity: Sensitivity },
}

/// Active project memory or a permanently reserved tombstone.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkGraphSnapshotMemoryState {
    Active {
        body: WorkGraphSnapshotText,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retiring_target: Option<crate::domain::ProjectMemoryRetiringTarget>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retiring_target_cleared: bool,
        sensitivity: Sensitivity,
        remembered_at: DateTime<Utc>,
        actor: ActorContext,
    },
    Tombstone {
        retired_at: DateTime<Utc>,
        actor: ActorContext,
    },
}

/// One key-ordered project-memory entry.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotMemoryRevision {
    pub revision: u64,
    pub body: WorkGraphSnapshotText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retiring_target: Option<crate::domain::ProjectMemoryRetiringTarget>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retiring_target_cleared: bool,
    pub sensitivity: Sensitivity,
    pub remembered_at: DateTime<Utc>,
    pub actor: ActorContext,
}

/// One key and its ordered superseded versions. Retirement carries no bodies.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
pub struct WorkGraphSnapshotMemory {
    pub key: String,
    pub history: Vec<WorkGraphSnapshotMemoryRevision>,
    #[serde(flatten)]
    pub state: WorkGraphSnapshotMemoryState,
}

/// Canonical deterministic snapshot body.
/// This save-side DTO is deliberately serialize-only. The load slice owns a
/// strict parser that rejects unknown flattened members before constructing it.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
pub struct WorkGraphSnapshotBody {
    #[serde(flatten)]
    pub summary: WorkGraphSnapshotSummary,
    pub items: Vec<WorkGraphSnapshotItem>,
    pub blockers: Vec<WorkGraphSnapshotBlocker>,
    pub sources: Vec<WorkGraphSnapshotSource>,
    pub records: Vec<WorkGraphSnapshotRecord>,
    pub memories: Vec<WorkGraphSnapshotMemory>,
}

/// Human/adapter preflight whose summary must equal the body summary.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
pub struct WorkGraphSnapshotManifest {
    pub exported_at: DateTime<Utc>,
    pub exporting_build: String,
    pub body_sha256: ObjectId,
    #[serde(flatten)]
    pub summary: WorkGraphSnapshotSummary,
}

/// One human-readable JSON document written by `engram graph save`.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
pub struct WorkGraphSnapshotDocument {
    pub body: WorkGraphSnapshotBody,
    pub manifest: WorkGraphSnapshotManifest,
}

/// Disclosure destination recorded before save bytes leave the process.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkGraphSnapshotDestinationKind {
    DefaultFile,
    File,
    Stdout,
}

/// Immutable source-store record of one attempted snapshot disclosure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotSavedEvent {
    /// `UUIDv7` identity for this disclosure attempt. It prevents two attempts
    /// at the same cut and timestamp from collapsing into one canonical row.
    pub attempt_id: String,
    pub schema_version: u16,
    pub project_id: ProjectId,
    pub as_of: WorkGraphSnapshotCut,
    pub widened: bool,
    pub widening_reason: Option<String>,
    pub redacted: WorkGraphSnapshotRedactedCounts,
    /// Older attempts did not record this measurement; absence is not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref_bodies: Option<usize>,
    pub body_sha256: ObjectId,
    pub destination_kind: WorkGraphSnapshotDestinationKind,
    pub actor: ActorContext,
    pub attempted_at: DateTime<Utc>,
}

/// Immutable destination-store audit of one successful snapshot load.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkGraphSnapshotLoadedEvent {
    pub attempt_id: String,
    pub schema_version: u16,
    pub project_id: ProjectId,
    pub as_of: WorkGraphSnapshotCut,
    pub exporting_build: String,
    pub widened: bool,
    pub widening_reason: Option<String>,
    pub redacted: WorkGraphSnapshotRedactedCounts,
    pub body_sha256: ObjectId,
    pub actor: ActorContext,
    pub loaded_at: DateTime<Utc>,
}

/// Exact validation result shared by dry-run and committed load receipts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkGraphSnapshotLoadPreview {
    pub body_sha256: ObjectId,
    pub summary: WorkGraphSnapshotSummary,
    pub lifecycle_counts: WorkGraphSnapshotLifecycleCounts,
    pub refs: Vec<String>,
    pub placeholder_memories: Vec<String>,
    pub completed_by_record: Vec<String>,
}

/// Exact item counts by durable planning lifecycle.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WorkGraphSnapshotLifecycleCounts {
    pub proposed: usize,
    pub open: usize,
    pub completed: usize,
    pub cancelled: usize,
    pub superseded: usize,
}

/// Result of either a dry-run or a committed graph load.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkGraphSnapshotLoadResult {
    pub loaded: bool,
    pub preview: WorkGraphSnapshotLoadPreview,
}

/// Snapshot bytes and identity returned only after the save audit commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkGraphSnapshotExport {
    pub document: WorkGraphSnapshotDocument,
    pub body_sha256: ObjectId,
    pub redactor_status: String,
}

/// Compares snapshot JSON without the two intentionally varying manifest fields.
/// Malformed JSON and duplicate members are never equivalent, even byte-for-byte.
pub fn graph_snapshot_files_are_equivalent(left: &[u8], right: &[u8]) -> bool {
    fn without_varying_manifest_fields(bytes: &[u8]) -> Option<Value> {
        let mut value = json_input::parse(bytes).ok()?;
        let manifest = value.get_mut("manifest")?.as_object_mut()?;
        manifest.get("exported_at")?.as_str()?;
        manifest.get("exporting_build")?.as_str()?;
        manifest.remove("exported_at")?;
        manifest.remove("exporting_build")?;
        Some(value)
    }
    matches!(
        (without_varying_manifest_fields(left), without_varying_manifest_fields(right)),
        (Some(left), Some(right)) if left == right
    )
}

/// Strictly parses one snapshot document, including the flattened container
/// members whose save-side DTOs intentionally do not derive `Deserialize`.
///
/// # Errors
///
/// Returns [`StoreError`] when the JSON is malformed or any member or scalar
/// representation would be discarded or rewritten by the compiled format.
pub fn parse_work_graph_snapshot_document(
    bytes: &[u8],
) -> Result<WorkGraphSnapshotDocument, StoreError> {
    let original = json_input::parse(bytes)?;
    let parsed: StrictDocument = serde_json::from_value(original.clone())?;
    let document: WorkGraphSnapshotDocument = parsed.into();
    if serde_json::to_value(&document)? != original {
        return Err(StoreError::InvalidGraphSnapshot(
            "snapshot contains a member or scalar representation not preserved by this build"
                .into(),
        ));
    }
    Ok(document)
}

/// Reads only the build-discrimination fields before the current build's
/// strict document decoder sees the rest of the payload. A future build may
/// add members that this build cannot decode, but it must still receive the
/// one generic different-build refusal rather than a misleading corruption
/// error.
pub(crate) fn preflight_work_graph_snapshot_build(bytes: &[u8]) -> Result<(), StoreError> {
    let value = json_input::parse(bytes)?;
    let body = value
        .get("body")
        .and_then(Value::as_object)
        .ok_or_else(|| StoreError::InvalidGraphSnapshot("snapshot body is missing".into()))?;
    let schema_version = body
        .get("schema_version")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| {
            StoreError::InvalidGraphSnapshot("snapshot schema version is invalid".into())
        })?;
    let format_fingerprint: ObjectId =
        serde_json::from_value(body.get("format_fingerprint").cloned().ok_or_else(|| {
            StoreError::InvalidGraphSnapshot("snapshot format fingerprint is missing".into())
        })?)
        .map_err(|error| StoreError::InvalidGraphSnapshot(error.to_string()))?;
    if schema_version != WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
        || format_fingerprint != work_graph_snapshot_format_fingerprint()?
    {
        return Err(StoreError::GraphDifferentBuild);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictDocument {
    body: StrictBody,
    manifest: StrictManifest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictBody {
    schema_version: u16,
    format_fingerprint: ObjectId,
    project_id: ProjectId,
    as_of: WorkGraphSnapshotCut,
    widened: bool,
    widening_reason: Option<String>,
    redacted: WorkGraphSnapshotRedactedCounts,
    secret_ref_bodies: usize,
    redactor_status: String,
    section_counts: WorkGraphSnapshotSectionCounts,
    items: Vec<WorkGraphSnapshotItem>,
    blockers: Vec<WorkGraphSnapshotBlocker>,
    sources: Vec<WorkGraphSnapshotSource>,
    records: Vec<StrictRecord>,
    memories: Vec<StrictMemory>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictManifest {
    exported_at: DateTime<Utc>,
    exporting_build: String,
    body_sha256: ObjectId,
    schema_version: u16,
    format_fingerprint: ObjectId,
    project_id: ProjectId,
    as_of: WorkGraphSnapshotCut,
    widened: bool,
    widening_reason: Option<String>,
    redacted: WorkGraphSnapshotRedactedCounts,
    secret_ref_bodies: usize,
    redactor_status: String,
    section_counts: WorkGraphSnapshotSectionCounts,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StrictRecord {
    Restored {
        work_id: WorkId,
        generation_index: usize,
        object_id: ObjectId,
        canonical_json: Value,
    },
    Native {
        work_id: WorkId,
        generation_index: usize,
        history: Box<WorkGraphSnapshotHistory>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum StrictMemory {
    Active {
        key: String,
        history: Vec<WorkGraphSnapshotMemoryRevision>,
        body: WorkGraphSnapshotText,
        #[serde(default)]
        retiring_target: Option<crate::domain::ProjectMemoryRetiringTarget>,
        #[serde(default)]
        retiring_target_cleared: bool,
        sensitivity: Sensitivity,
        remembered_at: DateTime<Utc>,
        actor: ActorContext,
    },
    Tombstone {
        key: String,
        history: Vec<WorkGraphSnapshotMemoryRevision>,
        retired_at: DateTime<Utc>,
        actor: ActorContext,
    },
}

impl StrictBody {
    fn summary(&self) -> WorkGraphSnapshotSummary {
        WorkGraphSnapshotSummary {
            schema_version: self.schema_version,
            format_fingerprint: self.format_fingerprint.clone(),
            project_id: self.project_id.clone(),
            as_of: self.as_of.clone(),
            widened: self.widened,
            widening_reason: self.widening_reason.clone(),
            redacted: self.redacted.clone(),
            secret_ref_bodies: self.secret_ref_bodies,
            redactor_status: self.redactor_status.clone(),
            section_counts: self.section_counts.clone(),
        }
    }
}

impl StrictManifest {
    fn summary(&self) -> WorkGraphSnapshotSummary {
        WorkGraphSnapshotSummary {
            schema_version: self.schema_version,
            format_fingerprint: self.format_fingerprint.clone(),
            project_id: self.project_id.clone(),
            as_of: self.as_of.clone(),
            widened: self.widened,
            widening_reason: self.widening_reason.clone(),
            redacted: self.redacted.clone(),
            secret_ref_bodies: self.secret_ref_bodies,
            redactor_status: self.redactor_status.clone(),
            section_counts: self.section_counts.clone(),
        }
    }
}

impl From<StrictRecord> for WorkGraphSnapshotRecord {
    fn from(value: StrictRecord) -> Self {
        match value {
            StrictRecord::Restored {
                work_id,
                generation_index,
                object_id,
                canonical_json,
            } => Self {
                work_id,
                generation_index,
                payload: WorkGraphSnapshotRecordPayload::Restored {
                    object_id,
                    canonical_json,
                },
            },
            StrictRecord::Native {
                work_id,
                generation_index,
                history,
            } => Self {
                work_id,
                generation_index,
                payload: WorkGraphSnapshotRecordPayload::Native { history },
            },
        }
    }
}

impl From<StrictMemory> for WorkGraphSnapshotMemory {
    fn from(value: StrictMemory) -> Self {
        match value {
            StrictMemory::Active {
                key,
                history,
                body,
                retiring_target,
                retiring_target_cleared,
                sensitivity,
                remembered_at,
                actor,
            } => Self {
                key,
                history,
                state: WorkGraphSnapshotMemoryState::Active {
                    body,
                    retiring_target,
                    retiring_target_cleared,
                    sensitivity,
                    remembered_at,
                    actor,
                },
            },
            StrictMemory::Tombstone {
                key,
                history,
                retired_at,
                actor,
            } => Self {
                key,
                history,
                state: WorkGraphSnapshotMemoryState::Tombstone { retired_at, actor },
            },
        }
    }
}

impl From<StrictDocument> for WorkGraphSnapshotDocument {
    fn from(value: StrictDocument) -> Self {
        let body_summary = value.body.summary();
        let manifest_summary = value.manifest.summary();
        Self {
            body: WorkGraphSnapshotBody {
                summary: body_summary,
                items: value.body.items,
                blockers: value.body.blockers,
                sources: value.body.sources,
                records: value.body.records.into_iter().map(Into::into).collect(),
                memories: value.body.memories.into_iter().map(Into::into).collect(),
            },
            manifest: WorkGraphSnapshotManifest {
                exported_at: value.manifest.exported_at,
                exporting_build: value.manifest.exporting_build,
                body_sha256: value.manifest.body_sha256,
                summary: manifest_summary,
            },
        }
    }
}

/// Returns the exporting build label carried only by the non-canonical manifest.
#[must_use]
pub fn work_graph_snapshot_exporting_build() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// Derives the format identity from the definition compiled with this build.
///
/// # Errors
///
/// Returns [`StoreError`] if the compiled definition cannot be canonicalized.
pub fn work_graph_snapshot_format_fingerprint() -> Result<ObjectId, StoreError> {
    Ok(
        CanonicalObject::freeze(&compiled_work_graph_snapshot_format()?)?
            .key()
            .clone(),
    )
}

fn compiled_work_graph_snapshot_format() -> Result<Value, StoreError> {
    let mut document_schema =
        serde_json::to_value(schemars::schema_for!(WorkGraphSnapshotDocument))?;
    let mut source_object_schema = serde_json::to_value(schemars::schema_for!(WorkSourceSnapshot))?;
    let mut restored_record_schema = serde_json::to_value(schemars::schema_for!(RestoredRecord))?;
    strip_schema_annotations(&mut document_schema);
    strip_schema_annotations(&mut source_object_schema);
    strip_schema_annotations(&mut restored_record_schema);
    Ok(json!({
        "schema_version": WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
        "schemas": {
            "document": document_schema,
            "source_canonical_json": source_object_schema,
            "restored_record_canonical_json": restored_record_schema
        },
        "sections": ["items", "blockers", "sources", "records", "memories"],
        "record_rules": {
            "restored": "verbatim_canonical_json",
            "native": "planning_history_without_execution_authority",
            "shared_completion_text": "inert_shared_text_revision_actor_identifies_completer_editor_unrecorded",
            "shared_completion_proof": "inert_link_to_previous_proof_and_admitted_planning"
        },
        "ordering": {
            "items": ["ref"],
            "blockers": ["item_ref", "blocker_id"],
            "sources": ["hash"],
            "records": ["item_ref", "generation_index"],
            "memories": ["key"]
        },
        "redaction": {
            "restricted": "placeholder_unless_widened",
            "secret_ref": "writer_asserted_body_carried_verbatim"
        }
    }))
}

fn strip_schema_annotations(value: &mut Value) {
    let Value::Object(schema) = value else {
        return;
    };
    for key in ["$schema", "title", "description", "examples"] {
        schema.remove(key);
    }
    for key in [
        "additionalItems",
        "additionalProperties",
        "contains",
        "contentSchema",
        "else",
        "if",
        "items",
        "not",
        "propertyNames",
        "then",
        "unevaluatedItems",
        "unevaluatedProperties",
    ] {
        if let Some(child) = schema.get_mut(key) {
            strip_schema_annotations(child);
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(Value::Array(children)) = schema.get_mut(key) {
            for child in children {
                strip_schema_annotations(child);
            }
        }
    }
    for key in [
        "$defs",
        "definitions",
        "dependentSchemas",
        "patternProperties",
        "properties",
    ] {
        if let Some(Value::Object(children)) = schema.get_mut(key) {
            for child in children.values_mut() {
                strip_schema_annotations(child);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(JsonSchema, Serialize)]
    struct NumericShape {
        value: i32,
        optional: Option<String>,
    }

    #[derive(JsonSchema, Serialize)]
    struct TextShape {
        value: String,
        optional: Option<String>,
    }

    #[derive(JsonSchema, Serialize)]
    struct RequiredShape {
        value: i32,
        optional: String,
    }

    #[derive(JsonSchema, Serialize)]
    struct NumericTitleShape {
        title: i32,
    }

    #[derive(JsonSchema, Serialize)]
    struct TextTitleShape {
        title: String,
    }

    fn schema_hash<T: JsonSchema>() -> ObjectId {
        let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
        strip_schema_annotations(&mut schema);
        CanonicalObject::freeze(&schema).unwrap().key().clone()
    }

    #[test]
    fn format_schema_identity_tracks_types_and_nullability() {
        assert_ne!(schema_hash::<NumericShape>(), schema_hash::<TextShape>());
        assert_ne!(
            schema_hash::<NumericShape>(),
            schema_hash::<RequiredShape>()
        );
        assert_ne!(
            schema_hash::<NumericTitleShape>(),
            schema_hash::<TextTitleShape>()
        );
    }

    /// A snapshot carries no verification requirement: items travel without
    /// their acceptance bindings, and no obligation or rule set is exported.
    /// So no requirement member, such as the removed environment pin, can
    /// change the snapshot format or reach snapshot load.
    #[test]
    fn the_snapshot_format_names_no_verification_requirement() {
        let format =
            serde_json::to_string(&compiled_work_graph_snapshot_format().unwrap()).unwrap();
        for member in [
            "check_kind",
            "check_fingerprint",
            "required_environment",
            "acceptance_bindings",
        ] {
            assert!(!format.contains(member), "{member}");
        }
    }

    #[test]
    fn format_definition_carries_the_restored_record_schema() {
        let format = compiled_work_graph_snapshot_format().unwrap();
        let schema = &format["schemas"]["restored_record_canonical_json"];
        assert!(schema.is_object());
        assert!(
            schema
                .pointer("/properties/item")
                .is_some_and(Value::is_object)
        );
        assert!(
            schema
                .pointer("/properties/relations")
                .is_some_and(Value::is_object)
        );
    }
}

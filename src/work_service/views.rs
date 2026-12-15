//! Agent-facing view and summary types projected from canonical local-work
//! state.

use super::WorkCurrentStatus;
use super::{
    ActorContext, ChildRequirement, ControlWorkBinding, DateTime, Deserialize, FromStr, JsonSchema,
    ObjectId, ProjectId, ProjectMemoryAdvertisement, ProjectMemoryFull, Sensitivity, Serialize,
    SessionId, Utc, VerificationKind, VerificationResult, WorkAvailability, WorkBlockerKind,
    WorkClaim, WorkEvidenceKind, WorkFeedEntry, WorkHandoffState, WorkId, WorkItemKind,
    WorkLifecycle, WorkObligationState, WorkPrerequisiteState, WorkRunId, WorkRunState,
    retiring_target_dropped_reminder, retiring_target_lines, terminal_safe_actor_label,
    terminal_safe_data_block,
};

/// Exact structured agent response for one full project-memory read.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProjectMemoryFullResponse {
    #[serde(flatten)]
    pub memory: ProjectMemoryFull,
    pub reminders: Vec<String>,
    pub next: Vec<String>,
}

impl ProjectMemoryFullResponse {
    #[must_use]
    pub(crate) fn new(
        memory: ProjectMemoryFull,
        names: crate::argument_names::ArgumentNames,
    ) -> Self {
        let mut next = Vec::new();
        let mut reminders = Vec::new();
        if memory.revision != memory.current_revision {
            if memory.revision > 1 {
                next.push(format!(
                    "engram work memories {} --full --revision {}",
                    memory.key,
                    memory.revision - 1
                ));
            }
            next.push(format!("engram work memories {} --full", memory.key));
        }
        if memory.revision == memory.current_revision
            && memory
                .retiring_state
                .as_ref()
                .is_some_and(|state| state.lifecycle == WorkLifecycle::Completed)
        {
            reminders.push(
                "retirement item completed; this memory is a forget candidate after review".into(),
            );
            next.push(format!("engram work forget {}", memory.key));
        }
        if memory.revision == memory.current_revision
            && let Some(dropped) = &memory.retiring_target_dropped
        {
            reminders.push(retiring_target_dropped_reminder(dropped, names));
        }
        next.push("engram work memories".into());
        Self {
            memory,
            reminders,
            next,
        }
    }

    #[must_use]
    pub(crate) fn terminal_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "memory {} (revision {}; current {}):",
                self.memory.key, self.memory.revision, self.memory.current_revision
            ),
            format!(
                "by {}",
                terminal_safe_actor_label(
                    &self.memory.actor_id,
                    self.memory.actor_context.as_deref()
                )
            ),
            terminal_safe_data_block(&self.memory.body),
        ];
        if let Some(source) = &self.memory.reported_source {
            lines.insert(
                2,
                format!(
                    "reported source: {} at {}; reason: {} (asserted; recorded locally by {})",
                    terminal_safe_actor_label(&source.actor_id, source.actor_context.as_deref()),
                    source.remembered_at,
                    super::terminal_safe_multiline(&source.reason),
                    terminal_safe_actor_label(
                        &self.memory.actor_id,
                        self.memory.actor_context.as_deref()
                    ),
                ),
            );
        }
        lines.extend(retiring_target_lines(
            self.memory.retiring_target.as_ref(),
            self.memory.retiring_state.as_ref(),
            self.memory.retiring_target_dropped.as_ref(),
            self.memory.revision == self.memory.current_revision,
        ));
        lines
    }
}

/// Transient source comparison for a sealed run; never serialized into delivery.
#[derive(Clone, Debug)]
pub(crate) struct SealedSourceView {
    pub seal: ObjectId,
    pub diagnostic: Option<crate::storage::SealedSourceDiagnostic>,
    pub unavailable: Option<&'static str>,
    pub continuation: Option<String>,
    pub details_omitted: bool,
}

/// Bounded `work_next` response using an ambient per-session project cursor.
/// Normally `changes` is one exact dense staged range. With `peek`, it is an
/// unstaged preview from the confirmed cursor, reprojected at `read_cut`;
/// there is no delivery token or acknowledgement. For normal delivery the
/// refreshed focus, readiness, catalog, and discovery share a later advisory
/// snapshot and may observe newer commits. Peek puts every section in one read
/// snapshot. Every mutation revalidates its canonical basis.
#[derive(Clone, Debug, Serialize)]
pub struct WorkNextView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peek: Option<WorkNextPeek>,
    pub build_fingerprint: Option<ObjectId>,
    pub read_cut: WorkNextReadCut,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_generation: Option<String>,
    pub session: AgentWorkSession,
    #[serde(flatten)]
    pub discovery: WorkDiscoveryView,
    #[serde(skip)]
    pub(crate) agent_lists: Option<WorkAgentNextLists>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<WorkFocusView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<Vec<ReadyWorkSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<WorkCatalogSummaryPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Vec<WorkChange>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memories: Option<ProjectMemorySignal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_through: Option<i64>,
    /// Opaque capability required with `delivered_through` to acknowledge a
    /// staged page. Replay returns the same token; it is never exposed by an
    /// error or agent-session projection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_token: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omissions: Vec<WorkSectionOmission>,
    /// Exact advisory candidate retained only until the outer agent renderer
    /// confirms that the signal survived its tighter byte budget.
    #[serde(skip)]
    pub(crate) memory_advertisement: Option<ProjectMemoryAdvertisement>,
    /// The agent reminder about a configured backup that needs attention,
    /// filled by the agent `next` from the recorded backup state.
    #[serde(skip)]
    pub(crate) backup_reminder: Option<String>,
    /// The agent reminder that this session's own claim lapsed, filled by
    /// the agent `next`; kept like the backup reminder, never renewing.
    #[serde(skip)]
    pub(crate) claim_lapse_reminder: Option<String>,
}

/// Disclosure for a non-advancing orientation read, never a delivery capability.
#[derive(Clone, Debug, Serialize)]
pub struct WorkNextPeek {
    pub delivery_advanced: bool,
    /// There are feed entries beyond this bounded preview, not necessarily
    /// visible peer changes. Repeating peek does not paginate them.
    pub more_changes_available: bool,
    /// The peek carried a context generation that no recorded memories
    /// listing of this session carries, so the session is told to list its
    /// memories before acting. It reports the host's assertion and what is
    /// recorded, never that a compaction happened or that notes were read.
    /// Absent when no generation was supplied or a listing carried it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub memory_listing_due: bool,
}

/// Diagnostic basis of the advisory snapshot, not the staged delivery range,
/// an acknowledgement, or execution authority. `observed_at` is the caller's
/// read instant; the project position orders the reflected committed state.
#[derive(Clone, Debug, Serialize)]
pub struct WorkNextReadCut {
    pub project_position: i64,
    pub observed_at: DateTime<Utc>,
}

/// Flat-word lists retained from the same cut as focus and discovery. The outer
/// renderer owns their tighter byte budget; they are not a second core packet.
#[derive(Clone, Debug)]
pub(crate) struct WorkAgentNextLists {
    pub held: Vec<(ReadyWorkSummary, DateTime<Utc>)>,
    pub ready: Vec<ReadyWorkSummary>,
    pub ready_navigation: Option<WorkReadyNavigation>,
    pub claims: Vec<(WorkId, SessionId, DateTime<Utc>)>,
}

/// Navigation for each retained prefix, including zero. Generated in the
/// advisory snapshot; the renderer selects after byte fitting, never refetches.
#[derive(Clone, Debug)]
pub(crate) struct WorkReadyNavigation {
    pub limit: u32,
    pub continuations: Vec<Option<WorkReadyContinuation>>,
}

/// Listing intent only; shell commands belong to the outer verb renderer.
#[derive(Clone, Debug)]
pub(crate) enum WorkReadyContinuation {
    Fresh,
    After(String),
}

impl WorkReadyNavigation {
    pub(crate) fn after_prefix(&self, shown: usize) -> Option<&WorkReadyContinuation> {
        self.continuations.get(shown).and_then(Option::as_ref)
    }
}

/// Recent participation is navigation, never a recorded obligation or authority.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WorkDiscoveryView {
    /// Compact recovery duties read in the same snapshot; core wire unchanged.
    #[serde(skip)]
    pub(crate) incoming_handoffs: Vec<WorkIncomingHandoff>,
    #[serde(skip)]
    pub(crate) incoming_handoffs_omitted: usize,
    /// The entire advisory group failed; no partial or unverified rows follow.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stranded_children_unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stranded_children_error_class: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stranded_children: Vec<WorkStrandedChild>,
    #[serde(skip_serializing_if = "discovery_count_is_zero")]
    pub stranded_children_omitted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stranded_children_next: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assigned: Vec<WorkDiscoverySummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub participated: Vec<WorkDiscoverySummary>,
    #[serde(skip_serializing_if = "discovery_count_is_zero")]
    pub assigned_omitted: usize,
    #[serde(skip_serializing_if = "discovery_count_is_zero")]
    pub participated_omitted: usize,
}

impl WorkDiscoveryView {
    pub(crate) fn shorten_status_previews(&mut self) -> bool {
        self.assigned.iter_mut().rev().any(|row| {
            super::shorten_status_previews(&mut row.current_status, &mut row.status_observation)
        })
    }

    pub(crate) fn shed_one(&mut self) -> bool {
        if self.participated.pop().is_some() {
            self.participated_omitted += 1;
            return true;
        }
        if self.assigned.pop().is_some() {
            self.assigned_omitted += 1;
            return true;
        }
        if self.incoming_handoffs.pop().is_some() {
            self.incoming_handoffs_omitted += 1;
            return true;
        }
        if self.stranded_children.pop().is_some() {
            self.stranded_children_omitted += 1;
            self.stranded_children_next = Some("engram work ls --blocked".into());
            return true;
        }
        false
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WorkIncomingHandoff {
    #[serde(rename = "ref")]
    pub(crate) work_ref: String,
    pub(crate) title: String,
    pub(crate) expires_at: DateTime<Utc>,
}

/// Snapshot advice only: neither a claim nor permission to execute.
#[derive(Clone, Debug, Serialize)]
pub struct WorkStrandedChild {
    #[serde(rename = "ref")]
    pub work_ref: String,
    pub parent_ref: String,
    pub child_requirement: ChildRequirement,
    pub title: String,
    pub blocked_reason: String,
    /// A detach intent or an admitted remedy for the current detach refusal.
    pub remedy: String,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde requires a borrowed field predicate"
)]
fn discovery_count_is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Serialize)]
pub struct WorkDiscoverySummary {
    /// Verified capture identity for the outer compact projection only.
    /// Not a new core/verbose wire field or a delivery cursor.
    #[serde(skip)]
    pub(crate) note_identity: Option<crate::storage::WorkRecordAddress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_status: Option<WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_observation: Option<WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<String>,
    #[serde(rename = "ref")]
    pub work_ref: String,
    pub title: String,
    pub holder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Asserted recorded session selected by the own-note discovery read,
    /// disclosed only when its canonical actor equals the reader's actor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note_session_id: Option<SessionId>,
    /// Set on a participated row reached through this reader's own asserted,
    /// non-defaulted actor in another session: navigation, never authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuity: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkDetachedFrom {
    #[serde(rename = "ref")]
    pub work_ref: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reason_truncated: bool,
}

/// Agent-safe navigation state. The tentative cursor and acknowledgement token
/// are intentionally hidden; callers may acknowledge only a page they received.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentWorkSession {
    pub project_id: ProjectId,
    pub session_id: SessionId,
    pub focused_work_id: Option<WorkId>,
    pub confirmed_project_cursor: i64,
    pub pending_delivery: bool,
    pub updated_at: DateTime<Utc>,
}

/// Optional project-wide filters carried by `work_next` without adding a
/// seventh protocol verb.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct WorkNextQuery {
    /// Sections to return. Empty means focus, ready, catalog, changes,
    /// discovery, and the project-memory signal. A changes-free query never
    /// stages or advances delivery.
    #[serde(default)]
    pub sections: Vec<WorkNextSection>,
    pub search: Option<String>,
    #[serde(default)]
    pub lifecycles: Vec<WorkLifecycle>,
    #[serde(default)]
    pub availabilities: Vec<WorkAvailability>,
    #[serde(default)]
    pub blocked_only: bool,
    pub assigned_to: Option<String>,
    pub label: Option<String>,
    pub after: Option<String>,
    /// Asserted host/client context generation. A value that no recorded
    /// memories listing of the session carries reannounces the project-memory
    /// signal, and makes a peek direct the session to list its
    /// memories; it creates no delivery cursor.
    pub context_generation: Option<String>,
}

/// Advisory project-memory advertisement carried by next: the count, whether
/// anything changed for this session, and, while changed, the keys changed
/// since the session's recorded position. `changes` is absent when the
/// session has no recorded position. It names keys, never memory text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectMemorySignal {
    pub count: usize,
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<crate::domain::ProjectMemoryKeyChanges>,
}

/// Selectable `work_next` response section.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkNextSection {
    Focus,
    Ready,
    Catalog,
    Changes,
    Memories,
    Assigned,
    Participated,
}

impl FromStr for WorkNextSection {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "focus" => Ok(Self::Focus),
            "ready" => Ok(Self::Ready),
            "catalog" => Ok(Self::Catalog),
            "changes" => Ok(Self::Changes),
            "memories" => Ok(Self::Memories),
            "assigned" => Ok(Self::Assigned),
            "participated" => Ok(Self::Participated),
            _ => {
                Err("expected focus, ready, catalog, changes, memories, assigned, or participated")
            }
        }
    }
}

/// The canonical producer of a source record, kept for display labels only:
/// its actor, the kind of actor it was recorded as, and its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DisplayProducer {
    pub(crate) actor_id: String,
    pub(crate) actor_kind: String,
    pub(crate) session_id: Option<SessionId>,
}

impl DisplayProducer {
    pub(crate) fn from_parts(
        actor_id: String,
        actor_kind: String,
        session_id: Option<SessionId>,
        source_tool: Option<&str>,
    ) -> Self {
        let session_id =
            session_id.filter(|_| super::identity::DisplayIdentity::uses_session(source_tool));
        Self {
            actor_id,
            actor_kind,
            session_id,
        }
    }

    pub(crate) fn of(actor: &crate::domain::ActorContext) -> Self {
        Self::from_parts(
            actor.actor_id.clone(),
            actor.actor_kind.clone(),
            actor.session_id.clone(),
            actor.source_tool.as_deref(),
        )
    }

    /// Its label for a reader.
    pub(crate) fn label(&self, identity: &super::identity::DisplayIdentity<'_>) -> String {
        identity.author(&self.actor_id, &self.actor_kind, self.session_id.as_ref())
    }

    /// Whether the record is the reader's own, by the rule that labels it
    /// "you".
    pub(crate) fn is_reader(&self, identity: &super::identity::DisplayIdentity<'_>) -> bool {
        identity.is_reader(&self.actor_id, &self.actor_kind, self.session_id.as_ref())
    }
}

/// One source record at an exact project-feed position, exposed as an
/// authority-redacted projection. The serialized `entry.object_id` field is
/// that record's id; a page is admitted by decoding it and by dense-interval
/// agreement, and the compact `delivery` is projected from the record, not fingerprinted.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkChange {
    #[serde(skip)]
    pub(crate) sealed_source: Option<super::SealedSourceView>,
    #[serde(skip)]
    pub(crate) history_display: Option<super::history_display::HistoryDisplay>,
    /// Read-side capture identity; never part of the frozen delivery bytes.
    #[serde(skip)]
    pub(crate) capture: Option<crate::storage::WorkRecordAddress>,
    /// A completion's checkpoint, only when its canonical operation provenance
    /// identifies the completion capture path. Seal membership alone is not enough.
    #[serde(skip)]
    pub(crate) completion_checkpoint: Option<ObjectId>,
    /// Transient canonical producer attribution for outer display only. Hydrated
    /// from the source record on fresh delivery and staged replay; never
    /// changes the frozen delivery payload.
    #[serde(skip)]
    pub(crate) display_producer: Option<DisplayProducer>,
    pub entry: WorkFeedEntry,
    /// Derived from the verified source actor for this receiving session;
    /// persisted in the exact staged page without exposing session identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_current_session: bool,
    pub delivery: WorkChangeProjection,
}

impl WorkChange {
    pub(crate) fn is_claim_transfer(&self) -> bool {
        self.history_display
            .as_ref()
            .is_some_and(super::history_display::HistoryDisplay::is_claim_transfer)
    }
}

/// Exact agent projection persisted beside an unacknowledged dense feed page.
/// Replays decode these bytes instead of rebuilding against mutable focus or
/// task bindings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct StagedWorkChangePage {
    pub(super) schema_version: u16,
    pub(crate) changes: Vec<WorkChange>,
    pub(super) omitted_count: usize,
}

/// Agent-facing projection of a verified feed object. Visible objects retain
/// their existing JSON shape; protected memory entries become a typed marker
/// so the dense project cursor can advance without disclosing their payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum WorkChangeProjection {
    Omitted(WorkChangeOmission),
    Visible(WorkChangeSummary),
}

/// Compact, non-canonical description of one verified source object. Fetch
/// content by the serialized `entry.object_id`
/// through an authorized object-specific read
/// when more detail is needed.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkChangeSummary {
    pub schema_version: u16,
    pub object_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_id: Option<WorkId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub change_kind: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    /// Optional host-asserted execution context. Actor identity remains in
    /// `actor_id`; this field is attribution only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_context: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Density-preserving marker for a feed object outside the current read boundary.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkChangeOmission {
    pub schema_version: u16,
    pub object_kind: String,
    pub omission: WorkChangeOmissionReason,
}

/// Why a verified project-feed object was not exposed to the agent.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkChangeOmissionReason {
    RestrictedSensitivity,
    OutsideFocusedRoot,
}

/// A response section was deliberately bounded without consuming omitted
/// project-feed positions.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkSectionOmission {
    pub section: WorkNextSection,
    pub reason: WorkSectionOmissionReason,
    pub omitted_count: usize,
}

/// Why an advisory response section is incomplete.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkSectionOmissionReason {
    ByteBudget,
    /// Dense change entries remain unconsumed for a later staged page.
    Staged,
    CountLimit,
    EvidenceCountLimit,
    UnfinishedChildCountLimit,
    TerminalChildCountLimit,
    DeadPrerequisiteCountLimit,
    PendingPrerequisiteCountLimit,
    SatisfiedPrerequisiteCountLimit,
}

/// Bounded work identity and planning fields used on the agent wire.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkItemSummary {
    #[serde(skip)]
    pub(crate) current_status: Option<WorkCurrentStatus>,
    #[serde(skip)]
    pub(crate) status_observation: Option<WorkCurrentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<String>,
    pub work_id: WorkId,
    pub short_ref: String,
    pub root_id: WorkId,
    pub parent_id: Option<WorkId>,
    /// Present only when this item is an optional child. Required children
    /// and roots keep the common agent response compact.
    #[serde(
        default = "default_child_requirement",
        skip_serializing_if = "child_requirement_is_required"
    )]
    pub child_requirement: ChildRequirement,
    pub title: String,
    pub outcome: String,
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub acceptance_count: usize,
    /// Criteria bound to typed verification requirements, by one-based
    /// position; each passes only on host-observed verification of its kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_bindings: Vec<crate::domain::AcceptanceBinding>,
    pub kind: WorkItemKind,
    pub priority: i32,
    pub labels: Vec<String>,
    pub assigned_to: Option<String>,
    /// The acceptance-evaluation mode this task pins, when it pins one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation_mode: Option<crate::domain::AcceptanceEvaluationMode>,
    pub lifecycle: WorkLifecycle,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restored: bool,
    pub revision: i64,
    pub active_run_id: Option<WorkRunId>,
    pub superseded_by: Option<WorkId>,
    /// Safe explicit inspection only; never part of ambient/core serialization.
    #[serde(skip)]
    pub(crate) required_child_successor: Option<crate::storage::RequiredChildSuccessor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prerequisite_state: Option<WorkPrerequisiteState>,
    pub updated_at: DateTime<Utc>,
}

/// Compact readiness card suitable for repeated ambient delivery.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReadyWorkSummary {
    pub work: WorkItemSummary,
    pub availability: WorkAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking_parent: Option<WorkLifecycle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_ancestor: Option<crate::domain::WorkBlockingAncestor>,
    pub reason_codes: Vec<crate::WorkReadinessReason>,
    pub why: Vec<String>,
    pub blocked_by: Vec<WorkId>,
    pub blocker_count: usize,
}

/// Bounded catalog page; `next_after` remains a stable continuation cursor.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkCatalogSummaryPage {
    pub items: Vec<ReadyWorkSummary>,
    pub next_after: Option<WorkId>,
}

/// Body-free memory index. `version` is the authorized on-demand read key.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkMemoryIndexEntry {
    pub memory_id: crate::MemoryId,
    pub version: ObjectId,
    pub status: crate::MemoryStatus,
    pub kind: crate::MemoryKind,
    pub title: String,
    pub sensitivity: Sensitivity,
    pub created_at: DateTime<Utc>,
}

/// Bounded focus history with an exact source count and newest summaries.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkHistoryView {
    pub total: usize,
    pub items: Vec<WorkChange>,
    pub omitted: usize,
}

/// One compact inert history entry recreated from a work-graph snapshot.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RestoredHistoryEntry {
    pub generation_index: usize,
    pub kind: String,
    pub summary: String,
    pub actor: ActorContext,
    pub created_at: DateTime<Utc>,
}

/// Bounded restored history with an exact source-entry count.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RestoredHistoryView {
    pub total: usize,
    pub items: Vec<RestoredHistoryEntry>,
    pub omitted: usize,
}

/// Bounded direct-parent navigation for the safe full-focus renderer.
#[derive(Clone, Debug)]
pub(crate) struct WorkParentSummary {
    pub short_ref: String,
    pub title: String,
    pub lifecycle: WorkLifecycle,
}

/// The host's read of one item (`work core inspect`): the bounded
/// `work_focus` view with `control_binding` always present, as the binding
/// session bind would accept for the caller's live claim, or an explicit null
/// when there is none. Null does not mean the caller lost the claim: a claim
/// with a pending handoff offer is still held and still shown in the view's
/// claim, but has no binding. Null and an absent key never mean different
/// things.
#[derive(Clone, Debug, Serialize)]
pub struct WorkInspectView {
    #[serde(flatten)]
    view: WorkFocusView,
}

impl WorkInspectView {
    /// Retains the complete focus, including its one explicit binding key.
    pub(crate) fn from_focus(view: WorkFocusView) -> Self {
        Self { view }
    }

    /// The complete bounded focus view, including its binding.
    #[must_use]
    pub fn view(&self) -> &WorkFocusView {
        &self.view
    }

    /// The binding session bind would accept for the caller's live claim, or
    /// `None` (serialized as null), including while the claim is held with a
    /// pending handoff offer.
    #[must_use]
    pub fn control_binding(&self) -> Option<&ControlWorkBinding> {
        self.view.control_binding.as_ref()
    }

    /// Fits the focus view so the whole answer, binding included, stays
    /// within the agent response budget.
    pub(crate) fn fit(&mut self) -> Result<(), crate::StoreError> {
        self.fit_within(super::MAX_AGENT_WORK_RESPONSE_BYTES)
    }

    /// Fits the focus view so the whole answer, binding included, stays
    /// within `budget` bytes, no larger than the agent response budget.
    pub(crate) fn fit_within(&mut self, budget: usize) -> Result<(), crate::StoreError> {
        let reserved = super::MAX_AGENT_WORK_RESPONSE_BYTES.saturating_sub(budget);
        super::projection::fit_focus_response_reserving(&mut self.view, reserved)
    }
}

/// The host's read of every claim the calling session holds in the project
/// (`work core held`): the newest claims first, then by work id, at most
/// [`MAX_HELD_CLAIMS`](super::MAX_HELD_CLAIMS) of them, with the exact count
/// left out. Every key is always present; null never stands for a missing
/// key.
#[derive(Clone, Debug, Serialize)]
pub struct WorkHeldView {
    pub items: Vec<WorkHeldClaim>,
    /// The session's focused item, or null. It need not be held.
    pub focused_work_id: Option<WorkId>,
    /// Every live claim the session holds in the project.
    pub total: usize,
    /// Claims beyond the bound, left out of `items`.
    pub omitted: usize,
}

/// One claim in [`WorkHeldView`].
#[derive(Clone, Debug, Serialize)]
pub struct WorkHeldClaim {
    pub work_id: WorkId,
    pub short_ref: String,
    pub claim_id: crate::domain::WorkClaimId,
    pub claim_fence: i64,
    /// When this session acquired the claim, by claiming it or by accepting
    /// a handoff. Renewals do not change it.
    pub claimed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Whether this item is the session's focus.
    pub focused: bool,
    /// The canonical work binding usable for this claim, or null, as
    /// while a handoff offer is pending. Null does not mean the claim is
    /// gone: the row is the claim.
    pub control_binding: Option<ControlWorkBinding>,
}

/// The open item's criteria that carry no evidence link yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnlinkedCriteriaView {
    /// Their one-based positions.
    pub(crate) positions: Vec<usize>,
    /// Whether any of them, all of them and not only the listed ones, has a
    /// binding whose newest obligation is still open, so passing its check
    /// would link it.
    pub(crate) bound_check_open: bool,
}

/// A session's selected focus as one read saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionFocus {
    /// The session has selected no item.
    Nothing,
    /// The selected item's short ref.
    Item(String),
}

/// Full bounded context for the ambient focused item.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkFocusView {
    /// General revision where the current acceptance contract began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_basis: Option<i64>,
    /// The completion origin is not asserted when its proof cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_origin_error_class: Option<String>,
    /// Current shared task text; the completion actor is not its author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revised_completion_text: Option<String>,
    /// Safe diagnostic when the optional shared completion text cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revised_completion_text_error_class: Option<String>,
    #[serde(skip)]
    pub(crate) revised_completion_text_bytes: Option<usize>,
    #[serde(skip)]
    pub(crate) sealed_source: Option<super::SealedSourceView>,
    /// Agent `show` only: the reading session's selected navigation focus,
    /// read in the same cut. Selection, not execution ownership, which the
    /// holder states separately.
    #[serde(skip)]
    pub(crate) session_focus: Option<SessionFocus>,
    /// Agent detail only; raw source attribution never widens the ambient wire.
    #[serde(skip)]
    pub(crate) source: Option<crate::domain::WorkSourceLookup>,
    /// Inert provenance failure must not hide intact local work context.
    #[serde(skip)]
    pub(crate) source_error_class: Option<&'static str>,
    /// Native frozen-seal disclosure for the agent detail renderer only.
    #[serde(skip)]
    pub(crate) acceptance_evidence: Option<super::WorkAcceptanceEvidence>,
    /// Advisory seal failures never prevent reading intact item/audit context.
    #[serde(skip)]
    pub(crate) acceptance_evidence_error_class: Option<&'static str>,
    /// Why a completed item's sealed provenance could not be read: the seal
    /// exists but its bound evaluation fails the shared check. A readable
    /// self-asserted seal has explicit provenance and no error class.
    #[serde(skip)]
    pub(crate) acceptance_provenance_error_class: Option<&'static str>,
    /// Newest acceptance evaluation on the open item's run, with the freshness
    /// completion would apply now; agent detail only.
    #[serde(skip)]
    pub(crate) acceptance_evaluation: Option<crate::storage::AcceptanceEvaluationStatus>,
    /// Whether this open item needs an evaluation before completion.
    #[serde(skip)]
    pub(crate) evaluated_policy: bool,
    /// The open item's only criterion when it is still the title placeholder
    /// it was created with, `"<title> is done"`: a sentence no evaluator can
    /// judge. Observed from the stored list, so it also names a placeholder
    /// an author typed by hand; agent detail only.
    #[serde(skip)]
    pub(crate) acceptance_placeholder: Option<String>,
    /// The open item's criteria that carry no evidence link yet under a
    /// self-asserted policy, so completion would seal them unlinked unless it
    /// links evidence; `None` when completed work or an evaluated policy
    /// makes the question moot. Agent detail only.
    #[serde(skip)]
    pub(crate) unlinked_criteria: Option<UnlinkedCriteriaView>,
    /// How many open-obligation advisory rows the safe show renderer retains.
    #[serde(skip)]
    pub(crate) evaluation_obligation_rows_visible: usize,
    /// How many verdict rows of the newest evaluation `show` still prints;
    /// the fitter sheds trailing rows with an exact omitted count.
    #[serde(skip)]
    pub(crate) evaluation_rows_visible: usize,
    /// Run-feed head of the open item's active run: the evidence basis an
    /// evaluator passes back so its record binds what it actually read.
    #[serde(skip)]
    pub(crate) evidence_basis: Option<i64>,
    /// Where a completed item's sealed acceptance came from; agent detail only.
    #[serde(skip)]
    pub(crate) acceptance_provenance: Option<super::WorkAcceptanceProvenance>,
    /// Where a completed item's work landed, read from its frozen seal; agent
    /// detail only. `None` when the seal records no landing.
    #[serde(skip)]
    pub(crate) landing: Option<crate::domain::CompletionLanding>,
    /// Why a completed item's landing could not be read: the seal read
    /// failed, or restored history completed it; agent detail only.
    #[serde(skip)]
    pub(crate) landing_unavailable: Option<&'static str>,
    pub session: AgentWorkSession,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_from: Option<WorkDetachedFrom>,
    pub status: ReadyWorkSummary,
    /// Safe full-focus navigation only; never changes the ambient/core wire.
    #[serde(skip)]
    pub(crate) parent: Option<WorkParentSummary>,
    /// True only while restored completion history, rather than a native
    /// completion seal, is the current completion authority.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub completed_by_record: bool,
    /// Summary focus bounds this with the same 192-byte compact text as other
    /// summary fields. Safe full-focus `show` retains the stored outcome when
    /// the receipt fits, and otherwise omits the whole field with stored-byte
    /// disclosure. `status.work.outcome` is the compact list summary in both
    /// cases.
    #[serde(default)]
    pub outcome: String,
    /// Agent-show metadata only; never part of the core/ambient wire.
    #[serde(skip)]
    pub(crate) title_stored_bytes: usize,
    /// Agent-show metadata only; never part of the core/ambient wire.
    #[serde(skip)]
    pub(crate) title_truncated: bool,
    /// Agent-show metadata only; never part of the core/ambient wire.
    #[serde(skip)]
    pub(crate) outcome_stored_bytes: usize,
    /// Agent-show metadata only; never part of the core/ambient wire.
    #[serde(skip)]
    pub(crate) outcome_omitted_bytes: Option<usize>,
    pub run: Option<WorkRunSummary>,
    pub claim: Option<WorkClaim>,
    /// Paste-ready native control binding for this session's bindable live
    /// claim, or explicit null. A held claim may be temporarily unbindable.
    #[serde(default)]
    pub control_binding: Option<ControlWorkBinding>,
    pub children: Vec<WorkItemSummary>,
    /// Exact number of direct children before relation-count or byte-budget
    /// trimming. Unfinished children precede the terminal remainder in the
    /// bounded `children` prefix.
    #[serde(default)]
    pub child_count: usize,
    /// Safe-show-only advisory from the complete direct-child set. Never a
    /// core/ambient field or a completion-authority carrier.
    #[serde(skip)]
    pub(crate) child_obligations: Option<WorkChildObligations>,
    pub prerequisites: Vec<WorkItemSummary>,
    pub handoffs: Vec<WorkHandoffSummary>,
    pub blockers: Vec<WorkBlockerSummary>,
    /// Exact number of active blockers before the bounded `blockers` prefix.
    /// Agent-show metadata only; never part of the core/ambient wire.
    #[serde(skip)]
    pub(crate) blocker_count: usize,
    pub evidence: Vec<ObjectId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_items: Vec<WorkEvidenceSummary>,
    /// Exact evidence membership count before the bounded focus selection.
    #[serde(default)]
    pub evidence_count: usize,
    /// Last evidence by authoritative order: native run-feed position when a
    /// run has evidence, otherwise restored per-item append position. Selected
    /// independently from the obligation-prioritized evidence page. Evidence
    /// timestamps are asserted metadata, never ordering authority. This
    /// fixed-size advisory is populated only for drill-down reads and retained
    /// while other focus rows trim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_evidence_item: Option<WorkEvidenceSummary>,
    pub obligation_page: WorkObligationPage,
    #[serde(default)]
    pub memories: Vec<WorkMemoryIndexEntry>,
    pub history: WorkHistoryView,
    /// Inert history imported from earlier stores. These entries never enter
    /// native feeds or completion authority.
    #[serde(default, skip_serializing_if = "restored_history_is_empty")]
    pub restored_history: RestoredHistoryView,
    /// Direct disposed required children for which the current project-bound
    /// caller can execute `work_update:waive_required_child` now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waivable_required_children: Vec<RequiredChildWaiverCandidate>,
    pub allowed_next: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omissions: Vec<WorkSectionOmission>,
}

fn restored_history_is_empty(history: &RestoredHistoryView) -> bool {
    history.total == 0
}

/// Compact agent-facing summary of one canonical run evidence object.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkEvidenceSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicability: Option<crate::VerificationApplicability>,
    /// Complete canonical actor for display labels; the bounded rich field
    /// below must not be mistaken for a distinct producer's identity.
    #[serde(skip)]
    pub(crate) display_actor_id: Option<String>,
    /// Every constructor must copy the recording actor's `actor.session_id`
    /// (including a genuine absence). Never substitute `producer_session_id`:
    /// typed verification/environment evidence uses it for the execution
    /// producer, which is not necessarily the actor recording the evidence.
    #[serde(skip)]
    pub(crate) display_actor_session_id: Option<SessionId>,
    /// The recording actor's kind, copied with its id and session, so that a
    /// record this session's actor made as another kind of actor is not
    /// labelled "you".
    #[serde(skip)]
    pub(crate) display_actor_kind: Option<String>,
    /// The record's position in its item's root-work feed, which every row
    /// of the evidence page has. Filled for every focus view that carries the
    /// latest note (show, the agent and host focus reads, record windows),
    /// never for `next`; only show's output reads it, emitting its rows in
    /// this order rather than by the asserted `created_at`.
    #[serde(skip)]
    pub(crate) root_position: Option<i64>,
    pub evidence: ObjectId,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub non_holder: bool,
    pub evidence_kind: WorkEvidenceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<WorkGateEvidenceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_kind: Option<VerificationKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_fingerprint: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_result: Option<VerificationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_fingerprint: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_components: Option<crate::EnvironmentComponents>,
    pub summary: String,
    pub created_at: DateTime<Utc>,
}

/// Typed gate discriminator retained beside the human-readable evidence line.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkGateEvidenceSummary {
    pub name: String,
    pub passed: bool,
    pub failed_count: usize,
}

/// Bounded agent-facing summary of one immutable run obligation.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkObligationSummary {
    pub obligation_id: crate::WorkObligationId,
    pub definition: ObjectId,
    /// Exact immutable rule-set identity selected when the obligation opened.
    pub rule_set: ObjectId,
    pub state: WorkObligationState,
    pub rule: crate::BuiltinObligationRuleRef,
    pub requirement: crate::VerificationRequirement,
    pub triggering_observation: ObjectId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ObjectId>,
    /// Asserted human operator attribution for a waiver. The free-form waiver
    /// reason remains host-private.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waived_by: Option<String>,
    /// The source change a waived obligation of the stock source-change rule
    /// was opened for: no matching passing test followed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untested_change: Option<UntestedSourceChange>,
    /// The source change a displaced obligation of a source-change rule,
    /// stock or operator-selected, was opened for: captured in another
    /// workspace before the claim's named root, and disclosed rather than
    /// verified or waived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displaced_change: Option<DisplacedSourceChange>,
    /// On an obligation of the stock source-change rule: how the host says
    /// it established the change that opened it. A host source observation,
    /// never verification. Absent when the host did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_source_change: Option<crate::SourceChangeDetection>,
    pub guidance: WorkObligationGuidance,
    /// Advisory classification at the read cut, recomputed by completion.
    #[serde(skip)]
    pub completion_action: Option<crate::storage::WorkObligationCompletionAction>,
}

/// A source change a named root displaced, disclosed on each displaced
/// obligation a source-change rule, stock or operator-selected, opened for it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DisplacedSourceChange {
    /// The host's id for the observed change.
    pub observation_id: String,
    /// The workspace the host recorded for the change, not the named root's.
    pub workspace_id: String,
    pub source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id_summary: Option<crate::source::SourceIdSummary>,
}

/// A source change that no matching passing test followed, disclosed on the
/// waived obligation the stock source-change rule opened for it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UntestedSourceChange {
    /// The host's id for the observed change.
    pub observation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id_summary: Option<crate::source::SourceIdSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    /// How the host says it established the change: a host source
    /// observation, never verification. Absent when the host did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_source_change: Option<crate::SourceChangeDetection>,
}

/// Count- and byte-bounded typed completion obligations. `omitted_count`
/// makes truncation explicit instead of overloading generic readiness prose.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct WorkObligationPage {
    pub items: Vec<WorkObligationSummary>,
    pub omitted_count: usize,
    /// Every source change on the run that no matching passing test
    /// followed, counted over all its obligations: the items above name
    /// those that fit, and the rest are omitted from the page.
    #[serde(default, skip_serializing_if = "discovery_count_is_zero")]
    pub untested_total: usize,
    /// Every source change on the run that a named root displaced, counted
    /// over all its obligations: the items above name those that fit.
    #[serde(default, skip_serializing_if = "discovery_count_is_zero")]
    pub displaced_total: usize,
    /// Open obligations counted over all of them, so a reader can tell
    /// whether any open one is among those the page leaves out. Absent on a
    /// page a receipt stored before the count existed, which is read as
    /// stored: any omission may then hide an open obligation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_total: Option<usize>,
    /// The page's run completed or a completion seal binds it: its rows are
    /// history and owe nothing, so `open_total` is 0 and every item's
    /// guidance is `none`. A row whose state is `open` here is no longer
    /// actionable: read live, it was opened after the run finished; in a
    /// replayed receipt, it is the row as recorded while the run was live.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub historical: bool,
    /// Exact pre-evaluation action count, computed over open rows before page fitting.
    #[serde(skip)]
    pub(crate) action_required_total: Option<usize>,
}

/// Deterministic next action derived from immutable obligation state and its
/// verification requirement. Waiver authority is intentionally absent.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkObligationGuidance {
    RecordVerificationThenCheckpoint {
        requirement: crate::VerificationRequirement,
    },
    None,
}

/// Bounded actionable input for one required-child completion waiver.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RequiredChildWaiverCandidate {
    pub work_id: WorkId,
    pub short_ref: String,
    pub lifecycle: WorkLifecycle,
}

/// Compact execution-generation state for focus packets.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkRunSummary {
    pub root_execution_id: crate::RootExecutionId,
    pub work_id: WorkId,
    pub run_id: WorkRunId,
    pub generation: i64,
    pub executor: Option<SessionId>,
    pub state: WorkRunState,
    pub revision: i64,
    pub last_checkpoint: Option<ObjectId>,
    pub completion_seal: Option<ObjectId>,
}

/// Compact live handoff state for focus packets.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkHandoffSummary {
    pub offer_id: crate::WorkHandoffOfferId,
    pub from: SessionId,
    pub to: SessionId,
    pub state: WorkHandoffState,
    pub expires_at: DateTime<Utc>,
}

/// Compact active blocker identity needed to construct an unblock request.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkBlockerSummary {
    pub blocker_id: String,
    pub kind: WorkBlockerKind,
    pub detail: String,
}

fn default_child_requirement() -> ChildRequirement {
    ChildRequirement::Required
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates receive a borrowed field"
)]
fn child_requirement_is_required(requirement: &ChildRequirement) -> bool {
    *requirement == ChildRequirement::Required
}
/// Transient child follow-up guidance; never part of a canonical completion seal.
#[derive(Clone, Debug, Default)]
pub(crate) struct WorkChildObligations {
    pub required_owed: WorkChildSummaryPage,
    pub open_optional: WorkChildSummaryPage,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WorkChildSummaryPage {
    pub items: Vec<WorkItemSummary>,
    pub total: usize,
    /// Derived before limiting; terminal owed children need all-lifecycle ls.
    pub includes_disposed: bool,
}

/// Transient child follow-up guidance; never part of a canonical completion seal.
pub(crate) struct WorkChildFollowupPage {
    pub items: Vec<WorkChildFollowup>,
    pub total: usize,
}

pub(crate) struct WorkChildFollowup {
    pub work: WorkItemSummary,
    /// Existing detach refusal reason and its executable navigation/remedy.
    pub refusal: Option<(String, String)>,
}

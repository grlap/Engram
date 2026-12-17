use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Write as _},
};

use super::{
    COMPLETED_WORK_LATE_FINDING_REFUSAL, DateTime, MAX_COMPACT_HOLDER_BYTES,
    MAX_COMPACT_LABEL_BYTES, MAX_COMPACT_LABEL_ITEMS, MAX_COMPACT_NEXT_JSON_BYTES,
    MAX_COMPACT_REMINDER_ITEMS, MAX_COMPACT_TITLE_BYTES, MAX_TEXT_NEXT_COMMANDS,
    ProjectMemorySignal, ReadyWorkSummary, Serialize, SessionId, StoreError, Utc, Value, WorkId,
    WorkItemKind, WorkNextSection, WorkNextView, WorkSectionOmissionReason, clock,
    compact_state_word, json, kind_word, lifecycle_word, render_agent_receipt_text, short,
    short_ref_for_work_id, short_with_limit, terminal_safe_line, terminal_short,
};
use crate::argument_names::ArgumentNames;

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShownBlockingAncestor {
    #[serde(rename = "ref")]
    pub(super) work_ref: String,
    pub(super) lifecycle: super::WorkLifecycle,
}

impl From<&crate::domain::WorkBlockingAncestor> for ShownBlockingAncestor {
    fn from(ancestor: &crate::domain::WorkBlockingAncestor) -> Self {
        Self {
            work_ref: ancestor.short_ref.clone(),
            lifecycle: ancestor.lifecycle,
        }
    }
}

pub(super) fn ancestor_reminder(ancestor: &crate::domain::WorkBlockingAncestor) -> String {
    format!(
        "execution blocked by ancestor {} ({})",
        ancestor.short_ref,
        lifecycle_word(ancestor.lifecycle)
    )
}

/// Short list row used by the agent words. Host-only `work core focus` remains
/// the rich-object boundary for identity and integrity metadata; Summary
/// `outcome` text is still the 192-byte compact bound. Absent claim and parent
/// fields are omitted to keep repeated navigation inexpensive.
#[derive(Clone, Debug, Serialize)]
pub(super) struct CompactWorkRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_status: Option<crate::work_service::WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status_observation: Option<crate::work_service::WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) external_ref: Option<String>,
    #[serde(rename = "ref")]
    pub(super) work_ref: String,
    pub(super) title: String,
    pub(super) state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) held_until: Option<String>,
    pub(super) priority: i32,
    pub(super) kind: WorkItemKind,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) labels_omitted: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) blocking_ancestor: Option<ShownBlockingAncestor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) blocked_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ready_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) remedy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_resolution: Option<super::child_obligations::ShowChildSuccessor>,
}

pub(super) fn ready_line(item: &ReadyWorkSummary) -> String {
    compact_row_line(&compact_row_for_display(item, &HashMap::new(), true))
}

pub(super) fn compact_row_line(item: &CompactWorkRow) -> String {
    let mut line = format!(
        "{} [{}] p{} {} \"{}\"",
        item.work_ref,
        kind_word(item.kind),
        item.priority,
        item.state,
        terminal_short(&item.title, MAX_COMPACT_TITLE_BYTES),
    );
    if let Some(external) = &item.external_ref {
        let _ = write!(line, " external:{}", terminal_short(external, 192));
    }
    if !item.labels.is_empty() {
        let labels = item
            .labels
            .iter()
            .map(|label| terminal_short(label, MAX_COMPACT_LABEL_BYTES))
            .collect::<Vec<_>>();
        let _ = write!(line, " labels:{}", labels.join(","));
    }
    if let Some(omitted) = item.labels_omitted {
        let _ = write!(line, " (+{omitted} labels)");
    }
    if let Some(parent_ref) = &item.parent_ref {
        let _ = write!(line, " ← {parent_ref}");
    }
    if let Some(reason) = &item.blocked_reason {
        let _ = write!(line, " — {}", terminal_safe_line(reason));
    }
    if let Some(reason) = &item.ready_reason {
        let _ = write!(line, " — {}", terminal_safe_line(reason));
    }
    if let Some(remedy) = &item.remedy {
        let _ = write!(line, " — {}", terminal_safe_line(remedy));
    }
    if let Some(resolution) = &item.child_resolution {
        let _ = write!(line, " — {}", resolution.line());
        if let Some(remedy) = &resolution.remedy {
            let _ = write!(line, " — {}", terminal_safe_line(remedy));
        }
    }
    if let (Some(holder), Some(held_until)) = (&item.holder, &item.held_until) {
        let _ = write!(
            line,
            " held by {} until {held_until}",
            terminal_short(holder, MAX_COMPACT_HOLDER_BYTES)
        );
    }
    super::append_status_text(
        &mut line,
        &item.work_ref,
        item.current_status.as_ref(),
        item.status_observation.as_ref(),
        "    ",
    );
    line
}

/// One deliberately bounded part of a compact `next` response. This mirrors
/// the core omission shape while adding the verb-owned `held`, `reminders`,
/// and `next` sections that do not exist in [`WorkNextSection`].
#[derive(Clone, Debug, Serialize)]
pub(super) struct CompactSectionOmission {
    pub(super) section: String,
    pub(super) reason: WorkSectionOmissionReason,
    pub(super) omitted_count: usize,
}

#[derive(Clone)]
pub(super) struct CompactNextReceipt {
    pub(super) focus_sealed_source: Option<super::sealed_source::SourceDiagnostic>,
    pub(super) recovery: Option<super::next_recovery::Recovery>,
    pub(super) ready_navigation: Option<crate::work_service::WorkReadyNavigation>,
    pub(super) peek: Option<crate::work_service::WorkNextPeek>,
    pub(super) read_cut: crate::work_service::WorkNextReadCut,
    pub(super) context_generation: Option<String>,
    pub(super) discovery: crate::work_service::WorkDiscoveryView,
    pub(super) focus: Option<CompactWorkRow>,
    /// Newest evaluation on the focused open item under an evaluated policy;
    /// shed together with the focus.
    pub(super) focus_evaluation: Option<CompactEvaluation>,
    /// Typed timing guidance retains exact counts while the compact fitter sheds rows.
    pub(super) evaluation_obligations: Option<super::evaluation_guidance::EvaluationObligations>,
    pub(super) held: Vec<CompactWorkRow>,
    pub(super) ready: Vec<CompactWorkRow>,
    pub(super) changes: Vec<super::next_context::CompactChange>,
    pub(super) memories: Option<ProjectMemorySignal>,
    pub(super) omissions: Vec<CompactSectionOmission>,
    pub(super) guidance: Guidance,
    /// The backup reminder, kept among the reminders right after the
    /// direction to list memories and never shed.
    pub(super) backup_reminder: Option<String>,
    /// The reminder that this session's own claim lapsed, kept right after
    /// the backup reminder and never shed.
    pub(super) claim_lapse_reminder: Option<String>,
}

/// One-line evaluation summary for `next`: mode, pass count, freshness.
#[derive(Clone, Debug)]
pub(super) struct CompactEvaluation {
    pub(super) summary: String,
    pub(super) value: Value,
}

impl CompactEvaluation {
    pub(super) fn from_status(status: &crate::storage::AcceptanceEvaluationStatus) -> Self {
        let mut value = json!({
            "mode": status.record.mode.word(),
            "passed": status.record.verdicts.iter().filter(|verdict| verdict.verdict == crate::AcceptanceVerdict::Pass).count(),
            "criteria": status.record.verdicts.len(),
            "stale": status.stale.map(crate::AcceptanceStaleReason::word),
            "evaluation": status.evaluation.as_str(),
        });
        if let Some(cause) = super::show::reroll_cause(status) {
            value["reroll"] = json!(cause);
        }
        Self {
            summary: super::show::evaluation_summary(status),
            value,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum CompactRowLocation {
    Ready(usize),
    Held(usize),
    Focus,
}

/// Words and commands derived for the agent from one core response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guidance {
    pub reminders: Vec<String>,
    pub next: Vec<String>,
}

/// One word's answer: text lines for the shell, the exact structured receipt
/// (existing shape plus `reminders` and `next`) for `--json` and MCP, and
/// whether something is still owed.
#[derive(Clone, Debug)]
pub struct Receipt {
    pub(super) lines: Vec<String>,
    build_footer: Option<String>,
    pub reminders: Vec<String>,
    pub next: Vec<String>,
    pub value: Value,
    /// A typed completion refusal: the shell exits with status 2.
    pub owed: bool,
}

impl Receipt {
    pub(super) fn with_build_identity(
        mut self,
        read_cut: &crate::work_service::WorkNextReadCut,
        context_generation: Option<&str>,
    ) -> Self {
        let identity = crate::build_identity::current();
        self.value["build_fingerprint"] = json!(identity.build_fingerprint);
        self.value["read_cut"] = json!(read_cut);
        if let Some(generation) = context_generation {
            self.value["context_generation"] = json!(generation);
        }
        self.build_footer = Some(format!(
            "build: {}; read cut: project {} observed_at {}{}",
            crate::build_identity::short_hash(
                identity
                    .build_fingerprint
                    .as_ref()
                    .map(crate::ObjectId::as_str)
            ),
            read_cut.project_position,
            read_cut.observed_at.to_rfc3339(),
            context_generation.map_or(String::new(), |generation| format!(
                "; context_generation {}",
                terminal_safe_line(generation)
            )),
        ));
        self
    }

    pub(super) fn with_reminder(mut self, reminder: String) -> Result<Self, super::VerbError> {
        self.reminders.push(reminder);
        self.value["reminders"] = json!(self.reminders);
        if !agent_receipt_fits(&self, super::MAX_AGENT_WORK_RESPONSE_BYTES)? {
            return Err(StoreError::InvalidWorkProjection(
                "add receipt exceeds the response budget".into(),
            )
            .into());
        }
        Ok(self)
    }

    pub(super) fn assemble(
        lines: Vec<String>,
        guidance: Guidance,
        value: Value,
        owed: bool,
    ) -> Self {
        let mut value = match value {
            Value::Object(map) => Value::Object(map),
            other => json!({ "result": other }),
        };
        value["reminders"] = json!(guidance.reminders);
        value["next"] = json!(guidance.next);
        Self {
            lines,
            build_footer: None,
            reminders: guidance.reminders,
            next: guidance.next,
            value,
            owed,
        }
    }

    /// Adds the caller's process-defaulted session handle to a successful CLI
    /// mutation receipt without changing the shared verb or MCP receipt by
    /// default. Owed completion refusals remain unchanged.
    #[must_use]
    pub fn with_effective_session_id(mut self, session_id: &SessionId) -> Self {
        if self.owed {
            return self;
        }
        if let Value::Object(fields) = &mut self.value {
            debug_assert!(!fields.contains_key("effective_session_id"));
            fields
                .entry("effective_session_id")
                .or_insert_with(|| Value::String(session_id.0.clone()));
        }
        self
    }

    /// Shell rendering: the receipt lines, then `reminders:` and at most four
    /// `next:` commands plus an explicit omission marker. Never contains
    /// fences or idempotency keys. Explicit note detail prints read-only
    /// canonical locators. Only `next` appends the
    /// compact diagnostic build token after all guidance.
    #[must_use]
    pub fn text(&self) -> String {
        // Data blocks are framed at their render sites. Reapply the same
        // policy here for core-owned terminal blocks; guidance is always one
        // human line per entry. Keep the structured strings untouched.
        let lines = self
            .lines
            .iter()
            .map(|line| super::terminal_data_block(line))
            .collect::<Vec<_>>();
        let reminders = self
            .reminders
            .iter()
            .map(|line| terminal_safe_line(line))
            .collect::<Vec<_>>();
        let next = self
            .next
            .iter()
            .map(|line| super::terminal_command(line))
            .collect::<Vec<_>>();
        let mut text = render_agent_receipt_text(&lines, &reminders, &next);
        if let Some(footer) = &self.build_footer {
            text.push('\n');
            text.push_str(footer);
        }
        text
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static SHOW_NOTE_FIT_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A core failure plus the item it concerned, when known.
#[derive(Debug)]
pub struct VerbError {
    pub error: StoreError,
    pub work_ref: Option<String>,
    /// Context only some refusals carry, kept behind one pointer.
    context: Option<Box<VerbErrorContext>>,
}

#[derive(Debug, Default)]
struct VerbErrorContext {
    listing_command: Option<String>,
    invalid_waiver: bool,
    /// The focus move the refused word made before it refused.
    focus_change: Option<super::focus_change::FocusDisclosure>,
    /// The refused read's retry intent, including whether next was a peek.
    retry_read: Option<ReadRetry>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ReadRetry {
    Next { peek: bool },
    Memories,
}

impl ReadRetry {
    fn command(self) -> &'static str {
        match self {
            Self::Next { peek: true } => "engram work next --peek",
            Self::Next { peek: false } => "engram work next",
            Self::Memories => "engram work memories",
        }
    }
}

pub(super) fn completion_recovery_cause_text(cause: &crate::WorkCompletionRecoveryCause) -> String {
    match cause {
        crate::WorkCompletionRecoveryCause::RequiredChildUnsealed { child } => format!(
            "RequiredChildUnsealed {{ child: {} }}",
            short_ref_for_work_id(*child),
        ),
        other => format!("{other:?}"),
    }
}

impl VerbError {
    pub(super) fn at(error: StoreError, work_ref: &str) -> Self {
        Self {
            error,
            work_ref: Some(work_ref.to_owned()),
            context: None,
        }
    }

    pub(super) fn for_listing(error: StoreError, command: &str) -> Self {
        Self {
            error,
            work_ref: None,
            context: Some(Box::new(VerbErrorContext {
                listing_command: Some(command.into()),
                ..VerbErrorContext::default()
            })),
        }
    }

    /// Retain the refused read's intent so guidance repeats that read.
    pub(super) fn retrying(mut self, read: ReadRetry) -> Self {
        self.context.get_or_insert_with(Box::default).retry_read = Some(read);
        self
    }

    pub(super) fn with_focus_change(
        mut self,
        disclosure: super::focus_change::FocusDisclosure,
    ) -> Self {
        self.context.get_or_insert_with(Box::default).focus_change = Some(disclosure);
        self
    }

    pub(super) fn for_waiver(error: StoreError, work_ref: &str) -> Self {
        let invalid_waiver = matches!(&error, StoreError::InvalidWork(_));
        let mut result = Self::at(error, work_ref);
        if invalid_waiver {
            result
                .context
                .get_or_insert_with(Box::default)
                .invalid_waiver = true;
        }
        result
    }

    pub(super) fn focus_change(&self) -> Option<&super::focus_change::FocusDisclosure> {
        self.context
            .as_ref()
            .and_then(|context| context.focus_change.as_ref())
    }

    /// The text line of the focus move this refused word made, if it moved.
    #[must_use]
    pub fn focus_change_line(&self) -> Option<&str> {
        self.focus_change()
            .map(|disclosure| disclosure.line.as_str())
    }

    /// Words and commands that resolve the failure, when a fixed table knows.
    #[must_use]
    pub fn guidance(&self) -> Guidance {
        self.guidance_with_holder("another session", ArgumentNames::Cli)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the fixed refusal-to-guidance table stays contiguous and exhaustively reviewable"
    )]
    pub(super) fn guidance_with_holder(&self, holder: &str, names: ArgumentNames) -> Guidance {
        // The refusal's headline already states the reason; guidance adds
        // only the fresh command.
        if let StoreError::WorkCatalogCursorInvalid { .. }
        | StoreError::WorkShowCursorInvalid { .. } = &self.error
        {
            return Guidance {
                reminders: Vec::new(),
                next: vec![
                    self.context
                        .as_ref()
                        .and_then(|context| context.listing_command.as_deref())
                        .unwrap_or("engram work ls")
                        .to_owned(),
                ],
            };
        }
        let typed_target = match &self.error {
            StoreError::WorkAncestorNotOpen { work, .. }
            | StoreError::WorkCompletionRecoveryRequired { work, .. } => {
                Some(short_ref_for_work_id(*work))
            }
            _ => None,
        };
        let target = self
            .work_ref
            .as_deref()
            .or(typed_target.as_deref())
            .unwrap_or("<ref>");
        if let StoreError::WorkNoteReferenceInvalid {
            reason,
            candidates,
            more,
            kind,
        } = &self.error
        {
            let target = super::record_windows::safe_reference_argument(target);
            let mut reminders = vec![reason.clone()];
            if *more > 0 {
                reminders.push(format!(
                    "{more} additional candidate locators omitted; inspect the note windows"
                ));
            }
            let next = match kind {
                crate::storage::WorkNoteReferenceFailureKind::InvalidOrAmbiguous => {
                    let mut commands = candidates
                        .iter()
                        .map(|locator| format!("engram work show {target} --note {locator}"))
                        .collect::<Vec<_>>();
                    commands.push(format!("engram work show {target} --notes"));
                    commands
                }
                crate::storage::WorkNoteReferenceFailureKind::LocalHistoryOnly => {
                    vec![format!("engram work show {target} --history")]
                }
                crate::storage::WorkNoteReferenceFailureKind::UnavailableRemoteRecord
                | crate::storage::WorkNoteReferenceFailureKind::UnavailableRestrictedTask => {
                    Vec::new()
                }
            };
            return Guidance { reminders, next };
        }
        let message = self.error.to_string();
        let (reminders, next): (Vec<String>, Vec<String>) = match &self.error {
            StoreError::StoreNotInitialized => (
                vec![message.clone()],
                vec!["engram init".into()],
            ),
            StoreError::WorkDecompositionRetryConflict { parent_ref, .. } => (
                vec![crate::storage::DECOMPOSITION_RETRY_REMEDY.into()],
                vec![format!("engram work show {parent_ref}")],
            ),
            StoreError::WorkClaimHeld { expires_at, .. } => (
                vec![format!(
                    "held by {holder} until {}",
                    claim_expiry_text(*expires_at)
                )],
                vec![format!("engram work show {target}")],
            ),
            StoreError::InvalidWork(reason) if reason == super::attribution::HANDOFF_DISPLAY_TARGET_REFUSAL => (
                vec![reason.clone()],
                vec!["engram work next --peek".into()],
            ),
            StoreError::WorkClaimMismatch { .. } => (
                vec!["this operation needs current claim authority; show the item before retrying".into()],
                vec![format!("engram work show {target}")],
            ),
            StoreError::WorkReleaseWaiverRequired { .. } => (
                vec![
                    "this session recorded no contribution here, so its release needs a reason; the reason is recorded as the attributed waiver of that missing contribution".into(),
                ],
                vec![format!("engram work update {target} --release --reason \"…\"")],
            ),
            StoreError::WorkClaimLapsed { expired_at, .. } => (
                vec![format!(
                    "claim lapsed at {}",
                    clock(*expired_at, Utc::now())
                )],
                vec![format!("engram work claim {target}")],
            ),
            StoreError::WorkCriterionLinkInvalid { criterion, reason } => (
                vec![criterion.map_or_else(|| (*reason).to_owned(), |position| format!("criterion {position}: {reason}"))],
                vec![format!("engram work show {target}"), format!("engram work show {target} --notes --gates")],
            ),
            StoreError::WorkCompletionRefused { reason, .. } => {
                let words = if reason.contains("at least one evidence")
                    || reason.contains("no checkpoint")
                {
                    "nothing has been noted for this execution yet; say what was delivered".into()
                } else {
                    reason.clone()
                };
                (
                    vec![words],
                    vec![
                        format!("engram work done {target} \"…\""),
                        format!("engram work note {target} \"…\""),
                    ],
                )
            }
            StoreError::AcceptanceEvaluationAdmissionRefused { cause, .. } => (
                vec![crate::work_service::evaluation_admission_remedy(cause)],
                vec![format!("engram work show {target}"), format!("engram work show {target} --notes --gates")],
            ),
            StoreError::WorkBoundVerificationRefused { cause, .. } => (
                // The record that decided a stale check follows the remedy as
                // its own reminder; the refusal's message keeps its words.
                std::iter::once(crate::work_service::bound_verification_remedy(cause))
                    .chain(cause.stale_source.as_ref().map(crate::domain::StaleVerificationSource::sentence))
                    .collect(),
                vec![
                    format!("engram work show {target}"),
                    format!("engram work show {target} --notes --gates"),
                ],
            ),
            StoreError::WorkCompletionRecoveryRequired { cause, .. } => (
                vec![format!("completion recovery is required: {}", completion_recovery_cause_text(cause))],
                vec![format!("engram work show {target}")],
            ),
            StoreError::AcceptanceCriteriaRequired { .. } => (
                vec![
                    "this item has no acceptance criteria; the project requires an acceptance evaluation, which needs at least one criterion, and the host refuses to evaluate without one: add criteria, have the host evaluate them, then run done again".into(),
                ],
                vec![
                    format!("engram work update {target} --accept \"…\""),
                    format!("engram work done {target}"),
                ],
            ),
            StoreError::WorkNotOpen(_) => (
                vec!["this item is not open".into()],
                vec![format!("engram work show {target}")],
            ),
            StoreError::WorkDetachRefused { reason, remedy, .. } => (vec![reason.clone()], vec![remedy.clone()]),
            StoreError::WorkRejectRefused { child_ref, blocking_ancestor_ref, reason, .. } => (
                vec![(*reason).to_string()],
                blocking_ancestor_ref.as_ref().map_or_else(
                    || vec![format!("engram work show {child_ref}")],
                    |ancestor| vec![
                        format!("engram work show {ancestor}"),
                        format!("engram work show {child_ref}"),
                        "engram work add \"Follow-up title\" --accept \"Delivery criterion\"".into(),
                    ],
                ),
            ),
            StoreError::WorkParentNotOpen { lifecycle, .. } => (
                vec![crate::storage::parent_not_open_remedy(*lifecycle).into()],
                if *lifecycle == super::WorkLifecycle::Proposed {
                    vec![format!("engram work show {target}")]
                } else {
                    vec!["engram work add \"Follow-up title\" --accept \"Delivery criterion\"".into()]
                },
            ),
            StoreError::WorkPeerDecompositionRefused { .. } => (
                vec!["ask the parent holder to add required children or prerequisites; peers may propose optional children".into()],
                vec![format!("engram work add \"Proposal title\" --under {target} --optional")],
            ),
            StoreError::WorkPrerequisiteAlreadySatisfied(_) => (
                vec!["this prerequisite is already satisfied; no edge is needed".into()],
                vec![format!("engram work show {target}")],
            ),
            StoreError::WorkNotFound(_) => {
                (vec!["no such item".into()], vec!["engram work ls".into()])
            }
            StoreError::WorkReferenceAmbiguous {
                candidates, more, ..
            } => ambiguous_reference_guidance(candidates, *more),
            StoreError::WorkImplicitTargetConflict(conflict) => {
                let crate::storage::ImplicitTargetConflict {
                    operation,
                    focus,
                    focus_state,
                    focus_lifecycle,
                    held,
                    ..
                } = conflict.as_ref();
                let mut next: Vec<String> = held
                    .iter()
                    .map(|work_ref| implicit_target_command(operation, work_ref))
                    .collect();
                next.push(implicit_focus_command(
                    operation,
                    focus,
                    *focus_state,
                    *focus_lifecycle,
                ));
                (vec![self.error.to_string()], next)
            }
            StoreError::WorkBareTargetAmbiguous(ambiguity) => (
                vec![self.error.to_string()],
                ambiguity
                    .held
                    .iter()
                    .map(|work_ref| implicit_target_command(&ambiguity.operation, work_ref))
                    .collect(),
            ),
            StoreError::ProjectMemoryExists(key) => (
                vec![match names {
                    ArgumentNames::Cli => format!(
                        "project memory {key} already exists; use remember --key {key} --revise to retain its attributed history"
                    ),
                    ArgumentNames::Mcp => format!(
                        "project memory {key} already exists; use remember with key {key} and revise to retain its attributed history"
                    ),
                }],
                vec![
                    format!("engram work memories {key} --full"),
                    "engram work memories".into(),
                ],
            ),
            StoreError::ProjectMemoryRetired(key) => (
                vec![format!(
                    "project memory {key} is retired permanently; retry remember with an explicit {}",
                    match names {
                        ArgumentNames::Cli => "--key",
                        ArgumentNames::Mcp => "key",
                    }
                )],
                vec!["engram work memories".into()],
            ),
            StoreError::ProjectMemoryNotFound(_) => (
                vec!["no project memory uses that key".into()],
                vec!["engram work memories".into()],
            ),
            StoreError::ProjectMemoryRevisionConflict { key, current, .. } => (
                vec![format!("project memory {key} is at revision {current}; inspect and reconcile before revising")],
                vec![format!("engram work memories {key} --full")],
            ),
            StoreError::ProjectMemoryRevisionNotFound { key, revision, current } => (
                vec![format!("project memory {key} has no revision {revision}; valid revisions are 1..{current}")],
                vec![format!("engram work memories {key} --full")],
            ),
            StoreError::ProjectMemorySectionNotFound(missing) => {
                let super::super::storage::MissingMemorySection { key, revision, section, sections } =
                    missing.as_ref();
                (
                    vec![if sections.is_empty() {
                        format!(
                            "project memory {key} revision {revision} has no sections; add `{section}` with {} and its markers",
                            match names {
                                ArgumentNames::Cli => "--append",
                                ArgumentNames::Mcp => "append",
                            }
                        )
                    } else {
                        format!(
                            "project memory {key} revision {revision} has no section `{section}`; its sections are: {}",
                            sections.join(", ")
                        )
                    }],
                    vec![format!("engram work memories {key} --full")],
                )
            }
            StoreError::ProjectMemoryBindingInvalid => (
                vec![
                    "the asserted actor/session binding for that project-memory action is absent or inconsistent".into(),
                ],
                Vec::new(),
            ),
            // Retry the refused read without the invalid generation.
            StoreError::InvalidProjectMemory(reason) if reason.contains("context_generation") => {
                let read = self
                    .context
                    .as_ref()
                    .and_then(|context| context.retry_read)
                    .unwrap_or(ReadRetry::Next { peek: false });
                (vec![reason.clone()], vec![read.command().into()])
            }
            StoreError::InvalidProjectMemory(reason) => {
                (vec![reason.clone()], vec!["engram work memories".into()])
            }
            StoreError::InvalidWork(reason) if reason.contains("does not exist") => {
                (vec!["no such item".into()], vec!["engram work ls".into()])
            }
            StoreError::InvalidWork(reason) if reason == super::GATE_WORK_REF_REQUIRED => (
                vec![super::GATE_WORK_REF_REQUIRED.into()],
                vec!["engram work next".into()],
            ),
            StoreError::InvalidWork(reason) if reason.contains("no focused work") => (
                vec!["no item is selected; name one or claim one first".into()],
                vec!["engram work next".into()],
            ),
            StoreError::WorkHandoffPending { .. } => (
                vec!["record status before offering; cancel the offer to resume holder mutations, or use your host's peer channel while waiting".into()],
                vec![format!("engram work handoff {target} --cancel \"…\"")],
            ),
            StoreError::WorkAncestorNotOpen { ancestor, .. } => (
                vec![ancestor_reminder(ancestor)],
                vec![format!("engram work show {target}"), format!("engram work show {}", ancestor.short_ref)],
            ),
            StoreError::InvalidWork(reason) if reason.starts_with("work is not ready:") => (
                vec!["this item is not ready; inspect its blockers or deferral".into()],
                vec![format!("engram work show {target}")],
            ),
            StoreError::InvalidWork(reason)
                if reason.contains("claim recovery requires an explicit attributed reason") =>
            {
                (
                    vec![reason.clone()],
                    vec![format!("engram work claim {target} --recover \"…\"")],
                )
            }
            StoreError::InvalidWork(reason)
                if reason == COMPLETED_WORK_LATE_FINDING_REFUSAL =>
            {
                (
                    vec![reason.clone()],
                    vec![format!("engram work note {target} \"…\"")],
                )
            }
            StoreError::InvalidWork(reason)
                if reason == crate::work_service::MULTIPLE_BLOCKERS_REFUSAL
                    || reason == crate::storage::UNKNOWN_BLOCKER_REFUSAL
                    || reason.starts_with(crate::storage::STALE_SELECTED_UNBLOCK_REFUSAL)
                    || reason.starts_with(crate::work_service::INTERRUPTED_SELECTED_UNBLOCK_PREFIX) =>
            {
                (vec![reason.clone()], vec![format!("engram work show {target}")])
            }
            StoreError::InvalidWork(_)
                if self.context.as_ref().is_some_and(|context| context.invalid_waiver) =>
            {
                (vec![message], vec![format!("engram work show {target}")])
            }
            StoreError::WorkRevisionConflict { .. } => (
                vec!["the item changed underneath this call; look again and repeat it".into()],
                vec![format!("engram work show {target}")],
            ),
            StoreError::AcceptanceBasisConflict { .. } => (
                vec!["read show again and use its acceptance_basis for a new evaluation attempt".into()],
                vec![format!("engram work show {target}")],
            ),
            _ => (vec![message], Vec::new()),
        };
        Guidance { reminders, next }
    }
}

pub(super) fn claim_expiry_text(expires_at: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(expires_at)
        .map_or_else(|| "its claim expires".into(), |at| clock(at, Utc::now()))
}

impl fmt::Display for VerbError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for VerbError {}

impl From<StoreError> for VerbError {
    fn from(error: StoreError) -> Self {
        Self {
            error,
            work_ref: None,
            context: None,
        }
    }
}

impl From<serde_json::Error> for VerbError {
    fn from(error: serde_json::Error) -> Self {
        StoreError::from(error).into()
    }
}

/// Compact application-receipt JSON bytes as the CLI writes them with
/// `--json`: the spaces of the locked-store phrase escaped, so no field spells
/// it. An MCP payload carries the same value and is never larger.
pub(super) fn compact_receipt_json_bytes(value: &Value) -> Result<usize, VerbError> {
    Ok(crate::storage::json_without_locked_store_phrase(&serde_json::to_string(value)?).len())
}

/// CLI `println` writes one trailing LF after the application receipt text.
pub(super) const CLI_RECEIPT_TRAILING_LF_BYTES: usize = 1;

/// Actual CLI terminal bytes: application text plus the final `println` LF.
pub(super) fn agent_receipt_terminal_bytes(text: &str) -> usize {
    text.len() + CLI_RECEIPT_TRAILING_LF_BYTES
}

/// One candidate fits only when both delivered surfaces stay strictly under budget.
///
/// Compact JSON stays payload-only. Terminal text includes the CLI trailing LF.
pub(super) fn agent_receipt_fits(receipt: &Receipt, budget: usize) -> Result<bool, VerbError> {
    Ok(agent_receipt_terminal_bytes(&receipt.text()) < budget
        && compact_receipt_json_bytes(&receipt.value)? < budget)
}

pub(super) fn append_changes_lines(
    lines: &mut Vec<String>,
    changes: &[String],
    not_delivered: usize,
) {
    if changes.is_empty() && not_delivered == 0 {
        return;
    }
    if not_delivered > 0 && changes.is_empty() {
        lines.push(format!(
            "changes by others (none on this page; {not_delivered} more arrive with your next call):"
        ));
    } else if not_delivered > 0 {
        lines.push(format!(
            "changes by others ({} shown, {} more arrive with your next call):",
            changes.len(),
            not_delivered
        ));
    } else {
        lines.push(format!(
            "changes by others ({} since your last call):",
            changes.len()
        ));
    }
    lines.extend(changes.iter().map(|change| format!("  {change}")));
}

pub(super) fn append_next_changes_lines(
    lines: &mut Vec<String>,
    changes: &[String],
    not_delivered: usize,
    peek: Option<&crate::work_service::WorkNextPeek>,
) {
    let Some(peek) = peek else {
        append_changes_lines(lines, changes, not_delivered);
        return;
    };
    lines.push(format!(
        "changes by others ({} shown since last confirmed delivery):",
        changes.len()
    ));
    lines.extend(changes.iter().map(|change| format!("  {change}")));
    if peek.more_changes_available {
        lines.push("  (more feed entries outside this bounded preview; engram work next advances delivery)".into());
    }
}

/// The memory detail names the peek's listing command, which carries the
/// host's context generation while that listing is due.
pub(super) fn append_peek_disclosure(
    lines: &mut Vec<String>,
    peek: Option<&crate::work_service::WorkNextPeek>,
    context_generation: Option<&str>,
) {
    lines.push("delivery: not advanced (peek; focus and cursors unchanged)".into());
    lines.push(format!(
        "memory detail: {}; changed compares the recorded advertisement, not whether notes were read or applied",
        super::terminal_command(&super::memory_recovery::listing_command(
            peek,
            context_generation
        ))
    ));
}

/// The explicit form of `operation` on a held item, offered when a bare word
/// was refused for an implicit target.
pub(super) fn implicit_target_command(operation: &str, work_ref: &str) -> String {
    match operation {
        "note" => format!("engram work note {work_ref} \"…\""),
        "gate" => format!("engram work gate NAME --work-ref {work_ref}"),
        "done" => format!("engram work done {work_ref} \"…\""),
        "update" => format!("engram work update {work_ref} …"),
        "evaluate" => format!("engram work evaluate {work_ref} …"),
        _ => format!("engram work show {work_ref}"),
    }
}

/// The command offered for the unheld focus: what `operation` can do there
/// as it stands, never one its state would refuse.
pub(super) fn implicit_focus_command(
    operation: &str,
    focus: &str,
    state: crate::storage::ImplicitFocusState,
    lifecycle: crate::domain::WorkLifecycle,
) -> String {
    use crate::storage::ImplicitFocusState as State;
    let completed = lifecycle == crate::domain::WorkLifecycle::Completed;
    match (operation, state) {
        // Admitted on the focus as it stands: a note on open work is an
        // observation and an independent evaluation acts on any open work;
        // planning acts on open work nobody holds.
        ("note" | "evaluate", State::Unclaimed | State::HeldElsewhere)
        | ("update", State::Unclaimed) => implicit_target_command(operation, focus),
        // On completed work a note or a gate is a late finding. Cancelled,
        // superseded and proposed work admits neither, so it falls through to
        // the read alone.
        ("note" | "gate", State::NotOpen) if completed => implicit_target_command(operation, focus),
        // On open work nobody holds, a gate or done needs the claim first.
        ("gate" | "done", State::Unclaimed) => format!("engram work claim {focus}"),
        _ => format!("engram work show {focus}"),
    }
}

pub(super) fn ambiguous_reference_guidance(
    candidates: &[crate::WorkReferenceCandidate],
    more: usize,
) -> (Vec<String>, Vec<String>) {
    let mut reminders = candidates
        .iter()
        .map(|candidate| {
            format!(
                "{} \"{}\" is {}; use its full id {}",
                candidate.short_ref,
                short(&candidate.title),
                lifecycle_word(candidate.lifecycle),
                candidate.work_id.0
            )
        })
        .collect::<Vec<_>>();
    if more > 0 {
        reminders.push(format!(
            "{more} additional ambiguous candidates were omitted"
        ));
    }
    let next = candidates
        .iter()
        .map(|candidate| format!("engram work show {}", candidate.work_id.0))
        .collect();
    (reminders, next)
}

pub(super) fn compact_ready_reason(
    availability: super::WorkAvailability,
    why: &[String],
) -> Option<String> {
    if availability != super::WorkAvailability::Ready {
        return None;
    }
    let reasons = why
        .iter()
        .filter(|reason| reason.as_str() != crate::PLAIN_READY_REASON)
        .cloned()
        .collect::<Vec<_>>();
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

pub(super) fn compact_row(
    status: &ReadyWorkSummary,
    claims: &HashMap<WorkId, (String, DateTime<Utc>)>,
) -> CompactWorkRow {
    let work = &status.work;
    let (holder, held_until) =
        claims
            .get(&work.work_id)
            .map_or((None, None), |(holder, expires_at)| {
                (
                    Some(holder.clone()),
                    Some(expires_at.format("%H:%M").to_string()),
                )
            });
    let (labels, labels_omitted) = compact_labels(&work.labels);
    CompactWorkRow {
        current_status: work.current_status.clone(),
        status_observation: work.status_observation.clone(),
        external_ref: work.external_ref.clone(),
        work_ref: work.short_ref.clone(),
        title: short_with_limit(&work.title, MAX_COMPACT_TITLE_BYTES),
        state: compact_state_word(work.lifecycle, status.availability).into(),
        holder,
        held_until,
        priority: work.priority,
        kind: work.kind,
        labels,
        labels_omitted,
        child_resolution: super::child_obligations::ShowChildSuccessor::for_work(work),
        parent_ref: work.parent_id.map(short_ref_for_work_id),
        blocking_ancestor: status
            .blocking_ancestor
            .as_ref()
            .map(ShownBlockingAncestor::from),
        blocked_reason: status.blocking_ancestor.as_ref().map(ancestor_reminder),
        ready_reason: compact_ready_reason(status.availability, &status.why),
        remedy: status
            .reason_codes
            .contains(&crate::WorkReadinessReason::DetachAvailable)
            .then(|| super::handlers::detach_command(&work.short_ref)),
    }
}

pub(super) fn compact_row_for_display(
    status: &ReadyWorkSummary,
    claims: &HashMap<WorkId, (String, DateTime<Utc>)>,
    full_ready_why: bool,
) -> CompactWorkRow {
    let mut row = compact_row(status, claims);
    if full_ready_why
        && status.availability == super::WorkAvailability::Ready
        && !status.why.is_empty()
    {
        row.ready_reason = Some(status.why.join("; "));
    }
    row
}

pub(super) fn compact_labels(labels: &[String]) -> (Vec<String>, Option<usize>) {
    let compact = labels
        .iter()
        .take(MAX_COMPACT_LABEL_ITEMS)
        .map(|label| short_with_limit(label, MAX_COMPACT_LABEL_BYTES))
        .collect::<Vec<_>>();
    let omitted = labels.len().saturating_sub(compact.len());
    (compact, (omitted > 0).then_some(omitted))
}

pub(super) fn compact_next_receipt(
    view: &WorkNextView,
    held: &[(ReadyWorkSummary, DateTime<Utc>)],
    ready: &[ReadyWorkSummary],
    changes: &[super::next_context::CompactChange],
    claims: &HashMap<WorkId, (String, DateTime<Utc>)>,
    guidance: &Guidance,
    ready_navigation: Option<crate::work_service::WorkReadyNavigation>,
) -> Result<CompactNextReceipt, VerbError> {
    let mut compact = CompactNextReceipt {
        focus_sealed_source: view.focus.as_ref().and_then(|focus| {
            focus.sealed_source.as_ref().map(|diagnostic| {
                super::sealed_source::SourceDiagnostic::terse(
                    diagnostic,
                    &focus.status.work.short_ref,
                )
            })
        }),
        recovery: view
            .peek
            .as_ref()
            .and(view.focus.as_ref())
            .map(super::next_recovery::Recovery::from_focus),
        ready_navigation,
        peek: view.peek.clone(),
        read_cut: view.read_cut.clone(),
        context_generation: view.context_generation.clone(),
        discovery: view.discovery.clone(),
        focus: view
            .focus
            .as_ref()
            .map(|focus| compact_row(&focus.status, claims)),
        focus_evaluation: view
            .focus
            .as_ref()
            .and_then(|focus| focus.acceptance_evaluation.as_ref())
            .map(CompactEvaluation::from_status),
        evaluation_obligations: view.focus.as_ref().and_then(|focus| {
            focus
                .evaluated_policy
                .then(|| {
                    super::evaluation_guidance::EvaluationObligations::from_page(
                        &focus.obligation_page,
                        focus.evidence_basis,
                        focus.evaluation_obligation_rows_visible,
                    )
                })
                .flatten()
        }),
        held: held
            .iter()
            .map(|(item, _)| compact_row(item, claims))
            .collect(),
        ready: ready.iter().map(|item| compact_row(item, claims)).collect(),
        changes: changes.to_vec(),
        memories: view.memories.clone(),
        omissions: view
            .omissions
            .iter()
            .map(|omission| CompactSectionOmission {
                section: compact_section_name(omission.section).into(),
                reason: omission.reason,
                omitted_count: omission.omitted_count,
            })
            .collect(),
        guidance: Guidance {
            reminders: guidance
                .reminders
                .iter()
                .filter(|reminder| !reminder.starts_with("open obligations: "))
                .filter(|reminder| !reminder.starts_with("open obligation "))
                .map(|reminder| short(reminder))
                .collect(),
            next: guidance.next.clone(),
        },
        backup_reminder: view.backup_reminder.clone(),
        claim_lapse_reminder: view.claim_lapse_reminder.as_ref().map(|r| r.text.clone()),
    };
    if compact.peek.is_some() {
        super::next_recovery::prepare(&mut compact);
    }
    if compact.guidance.reminders.len() > MAX_COMPACT_REMINDER_ITEMS {
        let omitted = compact.guidance.reminders.len() - MAX_COMPACT_REMINDER_ITEMS;
        compact
            .guidance
            .reminders
            .truncate(MAX_COMPACT_REMINDER_ITEMS);
        compact.omissions.push(CompactSectionOmission {
            section: "reminders".into(),
            reason: WorkSectionOmissionReason::CountLimit,
            omitted_count: omitted,
        });
    }
    if compact.guidance.next.len() > MAX_TEXT_NEXT_COMMANDS {
        let omitted = compact.guidance.next.len() - MAX_TEXT_NEXT_COMMANDS;
        compact.guidance.next.truncate(MAX_TEXT_NEXT_COMMANDS);
        compact.omissions.push(CompactSectionOmission {
            section: "next".into(),
            reason: WorkSectionOmissionReason::CountLimit,
            omitted_count: omitted,
        });
    }
    fit_compact_next(compact)
}

pub(super) fn fit_compact_next(
    compact: CompactNextReceipt,
) -> Result<CompactNextReceipt, VerbError> {
    fit_compact_next_to(compact, MAX_COMPACT_NEXT_JSON_BYTES)
}

pub(super) fn fit_compact_next_to(
    mut compact: CompactNextReceipt,
    max_bytes: usize,
) -> Result<CompactNextReceipt, VerbError> {
    loop {
        super::next_context::refresh_guidance(&mut compact);
        let value = compact_next_value(&compact);
        let current_bytes = compact_receipt_json_bytes(&value)?;
        // Escaped terminal data can be larger than its UTF-8 JSON value. Fit
        // the actual CLI emission, including guidance, the build footer, and
        // the final println LF. Compact JSON stays payload-only.
        let terminal_bytes = agent_receipt_terminal_bytes(
            &Receipt::assemble(
                compact_next_lines(&compact),
                compact.guidance.clone(),
                value,
                false,
            )
            .with_build_identity(&compact.read_cut, compact.context_generation.as_deref())
            .text(),
        );
        if current_bytes < max_bytes && terminal_bytes < max_bytes {
            return Ok(compact);
        }
        if (compact.peek.is_some()
            && compact.focus.as_mut().is_some_and(|row| {
                crate::work_service::shorten_status_previews(
                    &mut row.current_status,
                    &mut row.status_observation,
                )
            }))
            || compact.discovery.shorten_status_previews()
            || compact.held.iter_mut().rev().any(|row| {
                crate::work_service::shorten_status_previews(
                    &mut row.current_status,
                    &mut row.status_observation,
                )
            })
        {
            continue;
        }
        if compact.discovery.shed_one() {
            continue;
        }
        if compact.peek.is_none() && compact.memories.take().is_some() {
            // Keep this fixed-size advisory omission silent: the signal stays
            // unacknowledged and reannounces, while an omission row would be
            // larger than the value being removed.
            continue;
        }
        if compact
            .focus_sealed_source
            .as_mut()
            .is_some_and(super::sealed_source::SourceDiagnostic::omit_details)
        {
            continue;
        }
        if compact.changes.pop().is_some() {
            if let Some(peek) = &mut compact.peek {
                peek.more_changes_available = true;
            }
            record_compact_omission(&mut compact.omissions, "changes", 1);
            continue;
        }
        if shed_compact_labels(&mut compact, current_bytes)? {
            continue;
        }
        if compact.ready.pop().is_some() {
            record_compact_omission(&mut compact.omissions, "ready", 1);
            continue;
        }
        if compact
            .recovery
            .as_mut()
            .is_some_and(super::next_recovery::Recovery::shed_preview)
        {
            continue;
        }
        if compact.held.pop().is_some() {
            record_compact_omission(&mut compact.omissions, "held", 1);
            continue;
        }
        // The direction to list memories is the first reminder and stays;
        // the backup reminder follows it and stays too.
        let kept_reminders =
            usize::from(super::memory_recovery::reminder(compact.peek.as_ref()).is_some())
                + usize::from(compact.backup_reminder.is_some())
                + usize::from(compact.claim_lapse_reminder.is_some());
        if compact.guidance.reminders.len() > kept_reminders {
            compact.guidance.reminders.pop();
            record_compact_omission(&mut compact.omissions, "reminders", 1);
            continue;
        }
        if compact
            .evaluation_obligations
            .as_mut()
            .is_some_and(super::evaluation_guidance::EvaluationObligations::omit_one)
        {
            continue;
        }
        if compact.guidance.next.len() > 1 {
            compact.guidance.next.pop();
            record_compact_omission(&mut compact.omissions, "next", 1);
            continue;
        }
        compact.focus_evaluation = None;
        compact.focus_sealed_source = None;
        if compact.focus.take().is_some() {
            compact.recovery = None;
            compact.evaluation_obligations = None;
            record_compact_omission(&mut compact.omissions, "focus", 1);
            continue;
        }
        // Every remaining string is fixed or explicitly byte-bounded. This
        // final value fits the production budget. An artificially smaller
        // budget still cannot shed peek's non-advancement/memory disclosures.
        return Ok(compact);
    }
}

pub(super) fn shed_compact_labels(
    compact: &mut CompactNextReceipt,
    current_bytes: usize,
) -> Result<bool, VerbError> {
    for index in (0..compact.ready.len()).rev() {
        if try_shed_compact_labels(compact, CompactRowLocation::Ready(index), current_bytes)? {
            return Ok(true);
        }
    }
    for index in (0..compact.held.len()).rev() {
        if try_shed_compact_labels(compact, CompactRowLocation::Held(index), current_bytes)? {
            return Ok(true);
        }
    }
    try_shed_compact_labels(compact, CompactRowLocation::Focus, current_bytes)
}

pub(super) fn try_shed_compact_labels(
    compact: &mut CompactNextReceipt,
    location: CompactRowLocation,
    current_bytes: usize,
) -> Result<bool, VerbError> {
    let (labels, previous_omitted) = {
        let Some(row) = compact_row_at_mut(compact, location) else {
            return Ok(false);
        };
        if row.labels.is_empty() {
            return Ok(false);
        }
        let labels = std::mem::take(&mut row.labels);
        let previous_omitted = row.labels_omitted;
        row.labels_omitted = Some(previous_omitted.unwrap_or(0) + labels.len());
        (labels, previous_omitted)
    };
    let candidate_bytes = compact_receipt_json_bytes(&compact_next_value(compact))?;
    if candidate_bytes < current_bytes {
        return Ok(true);
    }
    if let Some(row) = compact_row_at_mut(compact, location) {
        row.labels = labels;
        row.labels_omitted = previous_omitted;
    }
    Ok(false)
}

pub(super) fn compact_row_at_mut(
    compact: &mut CompactNextReceipt,
    location: CompactRowLocation,
) -> Option<&mut CompactWorkRow> {
    match location {
        CompactRowLocation::Ready(index) => compact.ready.get_mut(index),
        CompactRowLocation::Held(index) => compact.held.get_mut(index),
        CompactRowLocation::Focus => compact.focus.as_mut(),
    }
}

pub(super) fn compact_next_value(compact: &CompactNextReceipt) -> Value {
    let context = super::next_context::Context::new(compact);
    let mut value = json!({
        // Identity participates in byte fitting, not a post-fit append.
        "build_fingerprint": crate::build_identity::current().build_fingerprint,
        "read_cut": compact.read_cut,
        "focus": compact.focus,
        "held": context.held.iter().map(|row| &row.value).collect::<Vec<_>>(),
        "ready": compact.ready,
        "changes": context.changes,
        "memories": compact.memories,
        "omissions": compact.omissions,
        "reminders": compact.guidance.reminders,
        "next": compact.guidance.next,
    });
    if let (Some(evaluation), true) = (&compact.focus_evaluation, compact.focus.is_some()) {
        value["focus"]["evaluation"] = evaluation.value.clone();
    }
    if let (Some(diagnostic), true) = (&compact.focus_sealed_source, compact.focus.is_some()) {
        value["focus"]["sealed_source"] = diagnostic.value.clone();
    }
    if let Some(advisory) = &compact.evaluation_obligations {
        value["evaluation_obligations"] = json!(advisory);
    }
    if let Some(recovery) = &compact.recovery {
        value["focus"]["recovery"] = json!(recovery);
    }
    if compact.peek.is_some() {
        value["details"] = json!(super::next_recovery::DETAILS_COMMAND);
        value["catalog_detail"] = json!(super::next_recovery::CATALOG_COMMAND);
        if let Some(offers) = super::next_recovery::incoming_handoffs_value(compact) {
            value["incoming_handoffs"] = offers;
        }
    }
    if let Some(navigation) = &compact.ready_navigation {
        let command = navigation
            .after_prefix(compact.ready.len())
            .map(super::listing::ready_navigation_command);
        value["ready_more"] = json!(command.is_some());
        value["ready_limit"] = json!(navigation.limit);
        if let Some(command) = command {
            value["ready_next"] = json!(command);
        }
    }
    if let Some(generation) = &compact.context_generation {
        value["context_generation"] = json!(generation);
    }
    if let Some(peek) = &compact.peek {
        value["peek"] = json!(peek);
        value["memories_detail"] = json!(super::memory_recovery::listing_command(
            Some(peek),
            compact.context_generation.as_deref(),
        ));
    }
    if let (Value::Object(discovery), Value::Object(receipt)) =
        (json!(compact.discovery), &mut value)
    {
        receipt.extend(discovery);
    }
    for (name, rows) in [
        ("assigned", &context.assigned),
        ("participated", &context.participated),
    ] {
        if !rows.is_empty() {
            value[name] = json!(rows.iter().map(|row| &row.value).collect::<Vec<_>>());
        }
    }
    value
}

pub(super) fn record_compact_omission(
    omissions: &mut Vec<CompactSectionOmission>,
    section: &str,
    omitted_count: usize,
) {
    if let Some(omission) = omissions.iter_mut().find(|omission| {
        omission.section == section && omission.reason == WorkSectionOmissionReason::ByteBudget
    }) {
        omission.omitted_count += omitted_count;
    } else {
        omissions.push(CompactSectionOmission {
            section: section.into(),
            reason: WorkSectionOmissionReason::ByteBudget,
            omitted_count,
        });
    }
}

pub(super) fn compact_section_name(section: WorkNextSection) -> &'static str {
    match section {
        WorkNextSection::Focus => "focus",
        WorkNextSection::Ready => "ready",
        WorkNextSection::Catalog => "catalog",
        WorkNextSection::Changes => "changes",
        WorkNextSection::Memories => "memories",
        WorkNextSection::Assigned => "assigned",
        WorkNextSection::Participated => "participated",
    }
}

pub(super) fn compact_next_lines(compact: &CompactNextReceipt) -> Vec<String> {
    let context = super::next_context::Context::new(compact);
    let mut lines = super::memory_recovery::opening_lines(
        compact.peek.as_ref(),
        compact.context_generation.as_deref(),
    );
    match &compact.focus {
        Some(focus) => {
            lines.push(format!("focus: {}", compact_row_line(focus)));
            if let Some(recovery) = &compact.recovery {
                lines.extend(recovery.lines());
            }
            if let Some(evaluation) = &compact.focus_evaluation {
                lines.push(format!("  evaluation: {}", evaluation.summary));
            }
            if let Some(diagnostic) = &compact.focus_sealed_source {
                lines.extend(diagnostic.lines.clone());
            }
        }
        None if compact_omitted(compact, "focus") > 0 => {
            lines.push("focus: omitted (byte budget)".into());
        }
        None => lines.push("focus: none".into()),
    }
    if let Some(advisory) = &compact.evaluation_obligations {
        lines.extend(advisory.reminder_lines());
    }
    lines.push(format!("held by you ({} shown):", compact.held.len()));
    for held in &context.held {
        lines.extend(held.lines.clone());
    }
    context.append_discovery_lines(&mut lines, &compact.discovery);
    lines.extend(super::next_recovery::incoming_handoffs_lines(compact));
    lines.push(format!("ready ({} shown):", compact.ready.len()));
    if let Some(navigation) = &compact.ready_navigation
        && navigation.after_prefix(compact.ready.len()).is_some()
    {
        lines.push(format!(
            "  compact cap: {}; inspect candidates before claiming",
            navigation.limit
        ));
    }
    for ready in &compact.ready {
        lines.push(format!("  {}", compact_row_line(ready)));
    }
    if let Some(command) = compact
        .ready_navigation
        .as_ref()
        .and_then(|navigation| navigation.after_prefix(compact.ready.len()))
        .map(super::listing::ready_navigation_command)
    {
        lines.push(format!(
            "  more ready candidates: {}",
            super::terminal_command(&command)
        ));
    }
    let staged_changes =
        compact_omitted_for_reason(compact, "changes", WorkSectionOmissionReason::Staged);
    let byte_budget_changes =
        compact_omitted_for_reason(compact, "changes", WorkSectionOmissionReason::ByteBudget);
    append_next_changes_lines(
        &mut lines,
        &context.changes,
        staged_changes,
        compact.peek.as_ref(),
    );
    if byte_budget_changes > 0 {
        if compact.peek.is_none() && compact.changes.is_empty() && staged_changes == 0 {
            lines.push("changes by others (none shown):".into());
        }
        lines.push(format!(
            "  ({byte_budget_changes} change entries omitted from this response by byte budget)"
        ));
    }
    if let Some(memories) = &compact.memories {
        lines.push(super::memory_recovery::signal_line(
            memories,
            compact.context_generation.as_deref(),
        ));
    }
    if compact.peek.is_some() {
        lines.push(format!(
            "broader bounded preview: {} (a new read)",
            super::next_recovery::DETAILS_COMMAND
        ));
        lines.push(format!(
            "omitted work: {}; follow catalog continuations, then show REF --notes for its records (new reads)",
            super::next_recovery::CATALOG_COMMAND
        ));
        append_peek_disclosure(
            &mut lines,
            compact.peek.as_ref(),
            compact.context_generation.as_deref(),
        );
    }
    let mut omitted_sections = HashSet::new();
    for omission in compact.omissions.iter().filter(|omission| {
        (omission.section != "changes" || omission.reason == WorkSectionOmissionReason::CountLimit)
            && omission.section != "focus"
            && omitted_sections.insert(omission.section.as_str())
    }) {
        lines.push(format!(
            "  ({} more {} not shown)",
            compact_omitted(compact, &omission.section),
            compact_section_word(&omission.section)
        ));
    }
    lines
}

pub(super) fn append_discovery_lines(
    lines: &mut Vec<String>,
    discovery: &crate::work_service::WorkDiscoveryView,
) {
    append_stranded_children_lines(lines, discovery);
    for (name, rows, omitted) in [
        ("assigned", &discovery.assigned, discovery.assigned_omitted),
        (
            "participated",
            &discovery.participated,
            discovery.participated_omitted,
        ),
    ] {
        if rows.is_empty() && omitted == 0 {
            continue;
        }
        lines.push(format!("{name} ({} shown):", rows.len()));
        for row in rows {
            append_discovery_row(lines, row);
        }
        if omitted > 0 {
            lines.push(format!("  ({omitted} more {name} not shown)"));
        }
    }
}

pub(super) fn append_stranded_children_lines(
    lines: &mut Vec<String>,
    discovery: &crate::work_service::WorkDiscoveryView,
) {
    if discovery.stranded_children_unavailable {
        lines.push(format!(
            "stranded children: unavailable ({})",
            discovery
                .stranded_children_error_class
                .unwrap_or("store_error")
        ));
        return;
    }
    if discovery.stranded_children.is_empty() && discovery.stranded_children_omitted == 0 {
        return;
    }
    lines.push(format!(
        "stranded children ({} shown):",
        discovery.stranded_children.len()
    ));
    for row in &discovery.stranded_children {
        lines.push(format!(
            "  {} \"{}\" under {} ({}): {}",
            row.work_ref,
            terminal_safe_line(&row.title),
            row.parent_ref,
            match row.child_requirement {
                crate::ChildRequirement::Required => "required",
                crate::ChildRequirement::Optional => "optional",
            },
            terminal_safe_line(&row.blocked_reason)
        ));
        lines.push(format!("    {}", terminal_safe_line(&row.remedy)));
    }
    if discovery.stranded_children_omitted > 0 {
        lines.push(format!(
            "  ({} more stranded children not shown)",
            discovery.stranded_children_omitted
        ));
        if let Some(command) = &discovery.stranded_children_next {
            lines.push(format!("  more blocked work: {command}"));
        }
    }
}

pub(super) fn append_discovery_row(
    lines: &mut Vec<String>,
    row: &crate::work_service::WorkDiscoverySummary,
) {
    let external = row
        .external_ref
        .as_ref()
        .map_or(String::new(), |reference| {
            format!(" external:{}", terminal_short(reference, 192))
        });
    let note = discovery_note_text(row);
    lines.push(format!(
        "  {} \"{}\" ({}){external}{note}",
        row.work_ref,
        terminal_safe_line(&row.title),
        terminal_safe_line(&row.holder)
    ));
    if let Some(status) = &row.current_status {
        lines.extend(super::status_text_lines(
            &row.work_ref,
            status,
            "status",
            "    ",
        ));
    }
    if let Some(peer) = &row.status_observation {
        lines.extend(super::status_text_lines(
            &row.work_ref,
            peer,
            "peer status observation",
            "    ",
        ));
    }
}

/// Marks a participated row reached through the reader's own asserted actor
/// in another session; it never says "you" for that other session.
pub(super) const SAME_ACTOR_DISCOVERY_MARKER: &str =
    " [note by same asserted actor, another session]";

pub(super) fn discovery_note_text(row: &crate::work_service::WorkDiscoverySummary) -> String {
    let continuity = if row.continuity.is_some() {
        SAME_ACTOR_DISCOVERY_MARKER
    } else {
        ""
    };
    row.note.as_ref().map_or(continuity.to_owned(), |note| {
        let marker = if row.note_session_id.is_some() {
            " [note session you]"
        } else {
            continuity
        };
        let separator = if marker.is_empty() { " " } else { " — " };
        let body = super::terminal_note_line(note);
        format!("{marker}{separator}{body}")
    })
}

pub(super) fn compact_omitted(compact: &CompactNextReceipt, section: &str) -> usize {
    compact
        .omissions
        .iter()
        .filter(|omission| omission.section == section)
        .map(|omission| omission.omitted_count)
        .sum()
}

pub(super) fn compact_omitted_for_reason(
    compact: &CompactNextReceipt,
    section: &str,
    reason: WorkSectionOmissionReason,
) -> usize {
    compact
        .omissions
        .iter()
        .filter(|omission| omission.section == section && omission.reason == reason)
        .map(|omission| omission.omitted_count)
        .sum()
}

pub(super) fn compact_section_word(section: &str) -> &'static str {
    match section {
        "focus" => "focus items",
        "held" => "held items",
        "ready" => "ready items",
        "catalog" => "catalog items",
        "changes" => "changes",
        "memories" => "memory signals",
        "reminders" => "reminders",
        "next" => "next commands",
        _ => "items",
    }
}

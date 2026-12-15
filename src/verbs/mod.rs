//! Fourteen-word agent surface over the six-operation work core and the
//! separate `evaluate` service entry.
//!
//! Every word here is a thin translation of flat CLI flags or MCP arguments
//! into existing [`LocalWorkService`] calls; `evaluate` reaches the
//! service's own evaluation entry, which the six-operation host protocol
//! does not expose. The agent never supplies JSON, fences, or idempotency
//! keys: keys are server-derived, focus is ambient, and every receipt
//! carries `reminders` (what is owed, in words)
//! and `next` (commands the agent can run now) derived by fixed tables from
//! the core's readiness strings, obligation page, and `allowed_next` tags.
//! Output includes record ids in note/detail locators, sealed evidence links,
//! acceptance evaluation output, and structured receipt fields such as `seal`
//! and `evidence`. `evaluate` also accepts full record ids of host-minted
//! verification or environment evidence on the active run.

use std::{path::PathBuf, sync::Arc};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ChildRequirement, LocalWorkService, ProjectId, SessionId, VerificationKind, WorkAvailability,
    WorkBlockerKind, WorkChildInput, WorkClaim, WorkClaimState, WorkCompleteInput,
    WorkCompleteResult, WorkCompletionCaptureInput, WorkEvidenceKind, WorkFocusView,
    WorkHandoffInput, WorkHandoffState, WorkId, WorkItemKind, WorkLifecycle, WorkNextQuery,
    WorkNextSection, WorkNextView, WorkObligationPage, WorkObligationState, WorkPrerequisiteState,
    WorkProposeInput, WorkProposeResult, WorkRevisionPatch, WorkUpdateInput,
    storage::StoreError,
    work_service::{
        COMPLETED_WORK_LATE_FINDING_REFUSAL, MAX_AGENT_WORK_RESPONSE_BYTES, MAX_TEXT_NEXT_COMMANDS,
        ProjectMemorySignal, ReadyWorkSummary, WORK_UPDATE_CLAIM_ACTION,
        WORK_UPDATE_CLAIM_RECOVERY_ACTION, WorkAttributionDefaults, WorkChange,
        WorkChangeProjection, WorkItemSummary, WorkSectionOmission, WorkSectionOmissionReason,
        actor_label, render_agent_receipt_text, terminal_safe_actor_label, terminal_safe_multiline,
    },
};

mod acceptance;
mod argument_wording;
#[cfg(test)]
pub(crate) use argument_wording::respell;
mod attribution;
mod child_obligations;
mod claim_lapse;
pub(crate) mod error_rendering;
pub use error_rendering::store_error_value;
mod criterion_links;
mod evaluation_guidance;
mod evaluation_windows;
mod focus_change;
mod handlers;
mod listing;
mod memory_change;
mod memory_recovery;
mod memory_retirement;
mod mutation;
mod next_context;
mod next_recovery;
mod obligation_reminders;
mod observation_windows;
mod receipts;
mod record_windows;
mod sealed_source;
mod show;
mod verification_assessment;

#[cfg(test)]
mod tests;

pub use handlers::{
    AddInput, AgentVerbs, ClaimInput, ClaimUnderInput, DoneInput, EvaluateInput, ForgetInput,
    GateInput, HandoffAction, HandoffInput, LsInput, MemoriesInput, NextInput, NoteInput,
    RememberInput, UpdateAction, UpdateInput,
};
pub use receipts::{Guidance, Receipt, VerbError};
pub use record_windows::ShowInput;

const DEFAULT_LIMIT: u32 = 20;
/// Maximum ready candidates in compact orientation; use `ls --ready` for more.
pub const MAX_NEXT_READY_CANDIDATES: u32 = 5;
const MAX_TEXT_LINE_BYTES: usize = 96;
/// Claim-transfer history lines carry the operator actor, holder, and reason
/// together, which exceeds the ordinary 96-byte preview line bound.
const MAX_CLAIM_TRANSFER_LINE_BYTES: usize = 256;
const MAX_COMPACT_NEXT_JSON_BYTES: usize = MAX_AGENT_WORK_RESPONSE_BYTES;
/// The budget a word that fits its receipt and can move focus fits it to,
/// leaving its focus disclosure room beside it.
const FOCUS_DISCLOSED_BUDGET: usize =
    MAX_AGENT_WORK_RESPONSE_BYTES - crate::storage::FOCUS_CHANGE_RESERVE;
const MAX_COMPACT_CHANGE_ITEMS: u32 = 8;
const MAX_COMPACT_TITLE_BYTES: usize = 80;
const MAX_COMPACT_LABEL_ITEMS: usize = 2;
const MAX_COMPACT_LABEL_BYTES: usize = 24;
const MAX_COMPACT_HOLDER_BYTES: usize = 48;
const MAX_COMPACT_REMINDER_ITEMS: usize = 4;
/// How many change pages one `next` reads past pages that held only the
/// actor's own actions.
pub(crate) const MAX_NEXT_PAGES: usize = 8;

/// Changes the core could not fit on the delivered page.
fn changes_not_delivered(view: &WorkNextView) -> usize {
    view.omissions
        .iter()
        .filter(|omission| omission.section == WorkNextSection::Changes)
        .map(|omission| omission.omitted_count)
        .sum()
}

#[derive(Clone, Copy)]
enum Holder<'a> {
    You(DateTime<Utc>),
    Other(
        &'a SessionId,
        DateTime<Utc>,
        crate::work_service::identity::DisplayIdentity<'a>,
    ),
    Nobody,
}

fn item_line(status: &ReadyWorkSummary, holder: Holder<'_>, now: DateTime<Utc>) -> String {
    // Unlike show::show_item_line, list receipts intentionally identify the
    // asserted peer session; terse show keeps that session relative.
    let work = &status.work;
    let state = match holder {
        Holder::You(expires_at) => format!("held by you until {}", clock(expires_at, now)),
        Holder::Other(session, expires_at, identity) => {
            format!(
                "held by {} until {}",
                identity.session(session),
                clock(expires_at, now)
            )
        }
        Holder::Nobody => availability_words(status).to_owned(),
    };
    let external = work
        .external_ref
        .as_ref()
        .map_or(String::new(), |reference| {
            format!(" external:{}", terminal_short(reference, 192))
        });
    let mut line = format!(
        "{} \"{}\"{external} — {state}",
        work.short_ref,
        short(&work.title)
    );
    append_status_text(
        &mut line,
        &work.short_ref,
        work.current_status.as_ref(),
        work.status_observation.as_ref(),
        "    ",
    );
    line
}

fn status_text_lines(
    work_ref: &str,
    status: &crate::work_service::WorkCurrentStatus,
    label: &str,
    indent: &str,
) -> Vec<String> {
    let body = terminal_note_block(&status.body_or_first_line);
    let mut body = body.split('\n');
    let relation = if status.by_relation.is_some() {
        " (same asserted actor, another session)"
    } else {
        ""
    };
    let mut lines = vec![format!(
        "{indent}{label}: [{}; {}{relation}] {}",
        status.recorded_at.to_rfc3339(),
        terminal_safe_line(&status.by),
        body.next().unwrap_or("")
    )];
    lines.extend(body.map(|line| format!("{indent}  | {line}")));
    if !status.complete {
        lines.push(format!(
            "{indent}  (status body omitted; read {})",
            terminal_command(&format!(
                "engram work show {work_ref} --note {}",
                status.locator
            ))
        ));
    }
    lines
}

fn append_status_text(
    line: &mut String,
    work_ref: &str,
    status: Option<&crate::work_service::WorkCurrentStatus>,
    peer: Option<&crate::work_service::WorkCurrentStatus>,
    indent: &str,
) {
    for (label, note) in [("status", status), ("peer status observation", peer)] {
        if let Some(note) = note {
            line.push('\n');
            line.push_str(&status_text_lines(work_ref, note, label, indent).join("\n"));
        }
    }
}

/// One line per change that is not the reader's own. Your own actions, those
/// the "you" label names, are already in your receipts and are skipped. A single `note` appends an
/// evidence object, an evidence-added event, and a checkpoint; they collapse
/// into one `noted` line. Summaries that repeat their change kind as a prefix
/// lose the prefix.
fn collapsed_changes(
    changes: &[WorkChange],
    identity: crate::work_service::identity::DisplayIdentity<'_>,
) -> Vec<next_context::CompactChange> {
    let visible = changes
        .iter()
        .map(|change| match &change.delivery {
            WorkChangeProjection::Visible(summary) => Some((
                summary
                    .work_ref
                    .clone()
                    .unwrap_or_else(|| summary.object_kind.clone()),
                summary.change_kind.clone(),
                change.history_display.as_ref().map_or_else(
                    || strip_kind_prefix(&summary.summary, &summary.change_kind),
                    |display| display.summary(true),
                ),
                summary.actor_id.clone(),
                summary.actor_context.clone(),
            )),
            WorkChangeProjection::Omitted(_) => None,
        })
        .collect::<Vec<_>>();
    // A change is the reader's own exactly when its author would be labelled
    // "you": this session, this actor, and the kind the agent words record
    // as. A record of this session made as another kind, or by another actor,
    // is in no receipt of the reader's and is listed with its label.
    let own = |change: &WorkChange| {
        change.from_current_session
            && change
                .display_producer
                .as_ref()
                .is_some_and(|producer| producer.is_reader(&identity))
    };
    let mut lines = Vec::new();
    let mut last_note: Option<crate::storage::WorkRecordAddress> = None;
    let mut source_seals = std::collections::HashSet::new();
    for (index, change) in changes.iter().enumerate() {
        let Some((subject, kind, text, actor_id, actor_context)) = visible[index].as_ref() else {
            last_note = None;
            if let WorkChangeProjection::Omitted(omission) = &change.delivery {
                lines
                    .push(format!("{} (not visible from your focus)", omission.object_kind).into());
            }
            continue;
        };
        if let Some(diagnostic) = &change.sealed_source {
            let first = source_seals.insert(diagnostic.seal.clone());
            if first {
                let rendered = sealed_source::SourceDiagnostic::new(diagnostic, subject);
                lines.push(next_context::CompactChange {
                    line: format!("{subject} {}", rendered.summary),
                    source_detail: rendered.detail,
                    subject: Some(subject.clone()),
                    attribution: format!("{subject} sealed source diagnostic"),
                    note: None,
                    max_line_bytes: None,
                });
            }
        }
        // Your own actions are already in your receipts.
        if own(change) {
            last_note = None;
            continue;
        }
        if kind == "evidence_added" {
            continue;
        }
        if matches!(kind.as_str(), "checkpoint" | "checkpointed") {
            let repeats_note = last_note
                .as_ref()
                .is_some_and(|note| change.capture.as_ref() == Some(note))
                // Canonical hydration also identifies a capture delivered on
                // an earlier page, including one whose completion was refused.
                || change.capture.as_ref().is_some_and(|capture| {
                    capture.member.is_none() && capture.hash != change.entry.object_id
                });
            let precedes_completion = change.capture.as_ref().is_some_and(|capture| {
                capture.member.is_none()
                    && changes.iter().any(|completion| {
                        !own(completion)
                            && matches!(completion.delivery, WorkChangeProjection::Visible(_))
                            && completion.completion_checkpoint.as_ref()
                                == Some(&change.entry.object_id)
                    })
            });
            if repeats_note || precedes_completion {
                continue;
            }
        }
        last_note = (kind == "evidence")
            .then(|| change.capture.clone())
            .flatten();
        let verb = match kind.as_str() {
            "evidence" => "noted",
            "checkpoint" => "checkpointed",
            other => other,
        };
        let rendered_text = if change.history_display.is_some() {
            terminal_safe_line(text)
        } else if matches!(kind.as_str(), "evidence" | "checkpoint") {
            short_note(text)
        } else {
            short(text)
        };
        let actor = actor_id.as_ref().map_or_else(String::new, |actor| {
            format!(
                " by {}",
                terminal_safe_actor_label(
                    &change.display_producer.as_ref().map_or_else(
                        || identity.actor(actor),
                        |producer| producer.label(&identity)
                    ),
                    actor_context.as_deref()
                )
            )
        });
        // A source change is what a peer must not lose to the line bound,
        // and the attribution can be long, so it comes after the text there.
        let line = if matches!(
            kind.as_str(),
            "execution_observation"
                | "untested_source_change"
                | crate::work_service::unadmitted::UNADMITTED_CHANGE_KIND
        ) {
            format!("{subject} {verb}: {rendered_text}{actor}")
        } else {
            format!("{subject} {verb}{actor}: {rendered_text}")
        };
        lines.push(next_context::CompactChange {
            line,
            subject: match &change.delivery {
                WorkChangeProjection::Visible(summary) => summary.work_ref.clone(),
                WorkChangeProjection::Omitted(_) => None,
            },
            attribution: format!("{subject} {verb}{actor}"),
            note: change
                .capture
                .clone()
                .map(|identity| (subject.clone(), identity)),
            source_detail: None,
            max_line_bytes: change
                .is_claim_transfer()
                .then_some(MAX_CLAIM_TRANSFER_LINE_BYTES),
        });
    }
    lines
}

pub(crate) const GATE_WORK_REF_REQUIRED: &str = argument_wording::GATE_NEEDS_TARGET.cli;
pub(crate) const EVALUATE_WORK_REF_REQUIRED: &str = argument_wording::EVALUATE_NEEDS_TARGET.cli;

fn strip_kind_prefix(summary: &str, kind: &str) -> String {
    let prefix = format!("{kind}: ");
    summary
        .strip_prefix(&prefix)
        .unwrap_or(summary)
        .trim()
        .to_owned()
}

fn availability_words(status: &ReadyWorkSummary) -> &'static str {
    compact_state_word(status.work.lifecycle, status.availability)
}

fn compact_state_word(lifecycle: WorkLifecycle, availability: WorkAvailability) -> &'static str {
    match lifecycle {
        WorkLifecycle::Open => availability_word(availability),
        lifecycle => lifecycle_word(lifecycle),
    }
}

fn availability_word(availability: WorkAvailability) -> &'static str {
    match availability {
        WorkAvailability::Ready => "ready",
        WorkAvailability::Claimed => "held",
        WorkAvailability::Active => "active",
        WorkAvailability::Blocked => "blocked",
        WorkAvailability::Deferred => "deferred",
        WorkAvailability::Waiting => "waiting",
        WorkAvailability::Closed => "closed",
    }
}

fn lifecycle_word(lifecycle: WorkLifecycle) -> &'static str {
    lifecycle.word()
}

fn evidence_kind_word(kind: WorkEvidenceKind) -> &'static str {
    kind.word()
}

fn child_summary_line(child: &WorkItemSummary) -> String {
    use std::fmt::Write as _;

    let requirement = if child.child_requirement == ChildRequirement::Optional {
        ", optional"
    } else {
        ""
    };
    let mut line = format!(
        "{} \"{}\" ({}{requirement})",
        child.short_ref,
        short(&child.title),
        lifecycle_word(child.lifecycle)
    );
    if let Some(resolution) = child_obligations::ShowChildSuccessor::for_work(child) {
        let _ = write!(line, " — {}", resolution.line());
    }
    line
}

fn kind_word(kind: WorkItemKind) -> &'static str {
    match kind {
        WorkItemKind::Task => "task",
        WorkItemKind::Bug => "bug",
        WorkItemKind::Feature => "feature",
        WorkItemKind::Epic => "epic",
        WorkItemKind::Chore => "chore",
        WorkItemKind::Research => "research",
    }
}

fn blocker_word(kind: WorkBlockerKind) -> &'static str {
    match kind {
        WorkBlockerKind::Manual => "blocked",
        WorkBlockerKind::HumanDecision => "needs a human decision",
        WorkBlockerKind::ExternalInput => "needs external input",
        WorkBlockerKind::Policy => "policy",
    }
}

fn section_word(section: WorkNextSection) -> &'static str {
    match section {
        WorkNextSection::Focus => "focus details",
        WorkNextSection::Ready => "ready items",
        WorkNextSection::Catalog => "items",
        WorkNextSection::Changes => "changes",
        WorkNextSection::Memories => "memory signals",
        WorkNextSection::Assigned => "assigned items",
        WorkNextSection::Participated => "participated items",
    }
}

fn held_suffix(holder: Holder<'_>, now: DateTime<Utc>) -> String {
    match holder {
        Holder::You(expires_at) => format!(" (held by you until {})", clock(expires_at, now)),
        Holder::Other(session, expires_at, identity) => {
            format!(
                " (held by {} until {})",
                identity.session(session),
                clock(expires_at, now)
            )
        }
        Holder::Nobody => String::new(),
    }
}

fn clock(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if at.date_naive() == now.date_naive() {
        at.format("%H:%M UTC").to_string()
    } else {
        at.format("%Y-%m-%d %H:%M UTC").to_string()
    }
}

fn short(text: &str) -> String {
    // Escape before bounding: a shortened human line must not retain a raw
    // control sequence. Structured title projections keep their source bytes.
    terminal_short(text, MAX_TEXT_LINE_BYTES)
}

/// Text-only bounding. Never substitute this for a structured projection.
fn terminal_short(text: &str, max_bytes: usize) -> String {
    short_with_limit(&terminal_safe_line(text), max_bytes)
}

/// Retain structural newlines for indented data blocks, but no raw tabs.
/// The shared terminal policy owns character classification and escaping.
/// Folding tabs cannot enlarge already-fitted core-owned memory blocks.
fn terminal_data_block(text: &str) -> String {
    terminal_safe_multiline(text).replace('\t', " ")
}

/// Shared prefix-free command framing for success receipts, MCP text, and CLI
/// error next-commands. Quoting stays with the builder; this only escapes
/// terminal controls, including the shared multiline policy's LF/tab exceptions.
fn terminal_command(text: &str) -> String {
    crate::work_service::terminal_error_command(text)
}

fn short_ref_for_work_id(work_id: WorkId) -> String {
    let simple = work_id.0.simple().to_string();
    format!("w-{}", simple.get(20..).unwrap_or(&simple))
}

fn short_with_limit(text: &str, max_bytes: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim_end())
}

/// Shared prefix-free single-line framing for success receipts, MCP text, and
/// CLI error lines. Not a store or JSON sanitizer.
fn terminal_safe_line(text: &str) -> String {
    crate::work_service::terminal_error_line(text)
}

/// Framing for untrusted note bodies; JSON retains the original source bytes.
fn escape_note_marker(mut body: String) -> String {
    use unicode_general_category::{GeneralCategory, get_general_category};

    if let Some(index) = body.find(|ch: char| {
        !ch.is_whitespace()
            && ch != '\u{2800}'
            && !is_default_ignorable_note_prefix(ch)
            && !matches!(
                get_general_category(ch),
                GeneralCategory::SpaceSeparator
                    | GeneralCategory::Format
                    | GeneralCategory::NonspacingMark
                    | GeneralCategory::EnclosingMark
            )
    }) && body[index..].starts_with('[')
    {
        body.insert(index, '\\');
    }
    body
}

fn is_default_ignorable_note_prefix(ch: char) -> bool {
    // Unicode 16.0 Default_Ignorable_Code_Point, matching our category tables:
    // https://www.unicode.org/Public/16.0.0/ucd/DerivedCoreProperties.txt
    // Sanitation runs first; its visible escapes remain visible. This set also
    // covers reserved code points that have no format or combining category.
    matches!(
        ch,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

fn terminal_note_line(text: &str) -> String {
    let indentation = text.chars().take_while(|ch| *ch == ' ').count();
    escape_note_marker(format!(
        "{}{}",
        " ".repeat(indentation),
        terminal_safe_line(text)
    ))
}

fn terminal_note_block(text: &str) -> String {
    terminal_data_block(text)
        .split('\n')
        .map(|line| escape_note_marker(line.to_owned()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn short_note(text: &str) -> String {
    short_with_limit(&terminal_note_line(text), MAX_TEXT_LINE_BYTES)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn trimmed(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect()
}

fn validate_priority(priority: Option<i32>) -> Result<Option<i32>, VerbError> {
    match priority {
        Some(value) if !(0..=4).contains(&value) => {
            Err(StoreError::InvalidWork("priority must be from 0 through 4".into()).into())
        }
        other => Ok(other),
    }
}

/// Stable child key derived from a title so `add --under` needs no key.
fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in title.chars().flat_map(char::to_lowercase) {
        if out.len() >= 48 {
            break;
        }
        if ch.is_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            out.push(ch);
            pending_dash = false;
        } else {
            pending_dash = true;
        }
    }
    if out.is_empty() { "child".into() } else { out }
}

/// Parses `--defer DATE` as RFC 3339, `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SS`
/// (the latter two in UTC).
///
/// # Errors
///
/// Returns the accepted forms when the text matches none of them.
pub fn parse_defer_date(value: &str) -> Result<DateTime<Utc>, String> {
    let value = value.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Ok(parsed.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc());
    }
    if let Ok(at) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
        return Ok(at.and_utc());
    }
    Err("expected an RFC 3339 timestamp, YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SS".into())
}

/// Whether text has the shape of a work reference (`w-` plus twelve hex
/// characters, or a full UUID) rather than free prose.
#[must_use]
pub fn looks_like_work_ref(value: &str) -> bool {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix("w-") {
        return hex.len() == 12 && hex.chars().all(|ch| ch.is_ascii_hexdigit());
    }
    uuid::Uuid::parse_str(value).is_ok()
}

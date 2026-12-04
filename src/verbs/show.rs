use crate::work_service::identity::DisplayIdentity;
use std::fmt::Write as _;

use super::child_obligations::ShowChildObligations;
use crate::work_service::{SessionFocus, WorkNextSection, WorkSectionOmissionReason};

use super::{
    ChildRequirement, DateTime, Holder, ReadyWorkSummary, Serialize, Utc, WorkAvailability,
    WorkBlockerKind, WorkChangeProjection, WorkClaim, WorkClaimState, WorkEvidenceKind,
    WorkFocusView, WorkHandoffState, WorkItemKind, WorkItemSummary, WorkLifecycle,
    WorkPrerequisiteState, WorkSectionOmission, actor_label, availability_words, blocker_word,
    child_summary_line, clock, evidence_kind_word, kind_word, lifecycle_word, short,
    short_ref_for_work_id, strip_kind_prefix,
};

/// Measure the actual safe projection, including guidance, before shedding.
/// Hidden core metadata must not consume an agent receipt's byte budget.
pub(super) fn fit_show_receipt(
    mut view: WorkFocusView,
    render: impl Fn(&WorkFocusView) -> Result<super::Receipt, super::VerbError>,
    max_bytes: usize,
) -> Result<super::Receipt, super::VerbError> {
    // Normalize the independently loaded latest note exactly as show does,
    // so byte shedding cannot count a page row already hidden by replacement.
    view.evidence_items = show_evidence(&view);
    match fit_show_sections(&mut view.clone(), &render, max_bytes) {
        Ok(receipt) => Ok(receipt),
        Err(error)
            if !view.outcome.is_empty()
                && view.outcome_omitted_bytes.is_none()
                && is_show_budget_error(&error) =>
        {
            view.outcome_omitted_bytes = Some(view.outcome_stored_bytes.max(view.outcome.len()));
            view.outcome.clear();
            fit_show_sections(&mut view, &render, max_bytes)
        }
        Err(error) => Err(error),
    }
}

fn is_show_budget_error(error: &super::VerbError) -> bool {
    matches!(
        error.error,
        super::StoreError::InvalidWorkProjection(ref reason)
            if reason == "show metadata exceeds the agent response byte budget"
    )
}

fn fit_show_sections(
    view: &mut WorkFocusView,
    render: &impl Fn(&WorkFocusView) -> Result<super::Receipt, super::VerbError>,
    max_bytes: usize,
) -> Result<super::Receipt, super::VerbError> {
    loop {
        let receipt = render(view)?;
        if show_fits(&receipt, max_bytes)? {
            return Ok(receipt);
        }
        if !shed_show_context_once(view) {
            return fit_acceptance_prefix(view, render, max_bytes);
        }
        record_show_omission(view, 1);
    }
}

fn show_fits(receipt: &super::Receipt, max_bytes: usize) -> Result<bool, super::VerbError> {
    super::receipts::agent_receipt_fits(receipt, max_bytes)
}

fn record_show_omission(view: &mut WorkFocusView, count: usize) {
    if let Some(omission) = view.omissions.iter_mut().find(|entry| {
        entry.section == WorkNextSection::Focus
            && entry.reason == WorkSectionOmissionReason::ByteBudget
    }) {
        omission.omitted_count += count;
    } else {
        view.omissions.push(WorkSectionOmission {
            section: WorkNextSection::Focus,
            reason: WorkSectionOmissionReason::ByteBudget,
            omitted_count: count,
        });
    }
}

fn fit_acceptance_prefix(
    view: &mut WorkFocusView,
    render: &impl Fn(&WorkFocusView) -> Result<super::Receipt, super::VerbError>,
    max_bytes: usize,
) -> Result<super::Receipt, super::VerbError> {
    // The full list already failed. Search only whole proper prefixes, with
    // exact omission metadata in every probe, rather than rendering N tails.
    let criteria = std::mem::take(&mut view.status.work.acceptance);
    let omissions = view.omissions.clone();
    let (mut lower, mut upper) = (0, criteria.len());
    let mut best = None;
    while lower < upper {
        let visible = lower + (upper - lower) / 2;
        view.status.work.acceptance = criteria[..visible].to_vec();
        view.omissions.clone_from(&omissions);
        record_show_omission(view, criteria.len() - visible);
        let receipt = render(view)?;
        if show_fits(&receipt, max_bytes)? {
            best = Some(receipt);
            lower = visible + 1;
        } else {
            upper = visible;
        }
    }
    if best.is_none()
        && let Some(facts) = view.acceptance_evidence.take()
    {
        // Keep the frozen positions before decorative/current criterion text.
        // If even the body-free contract cannot fit, shed whole positions too.
        view.status.work.acceptance.clear();
        view.omissions.clone_from(&omissions);
        record_show_omission(view, criteria.len());
        let receipt = super::acceptance::fit_done(
            &facts,
            |page| {
                // Render bounded facts in the header, before any record window.
                // Window replacement must never remove only the text twin.
                let mut bounded = view.clone();
                bounded.acceptance_evidence = Some(page.facts());
                if page.omitted_count() > 0 {
                    record_show_omission(&mut bounded, page.omitted_count());
                }
                render(&bounded)
            },
            max_bytes,
        )?;
        if show_fits(&receipt, max_bytes)? {
            return Ok(receipt);
        }
    }
    best.ok_or_else(|| {
        super::StoreError::InvalidWorkProjection(
            "show metadata exceeds the agent response byte budget".into(),
        )
        .into()
    })
}

pub(super) fn shed_show_context_once(view: &mut WorkFocusView) -> bool {
    if let Some(source) = &mut view.sealed_source
        && !source.details_omitted
        && source
            .diagnostic
            .as_ref()
            .is_some_and(|facts| facts.evaluation.is_some())
    {
        source.details_omitted = true;
        return true;
    }
    if crate::work_service::shorten_status_previews(
        &mut view.status.work.current_status,
        &mut view.status.work.status_observation,
    ) {
        return true;
    }
    // Omit the whole recoverable reason before sacrificing useful context or
    // the item's own contract. Its origin and navigation remain visible.
    if let Some(origin) = view.detached_from.as_mut()
        && !origin.reason.is_empty()
    {
        origin.reason.clear();
        // On the full-text path the carrier's loss flag means whole omission.
        origin.reason_truncated = true;
        return true;
    }
    // Only remove fields actually emitted by show. In particular, memories,
    // obligations, and child acceptance metadata are not presentation rows.
    // History is held oldest first: shed the oldest shown event and keep the
    // newest.
    if let Some(index) = view
        .history
        .items
        .iter()
        .position(|entry| matches!(entry.delivery, WorkChangeProjection::Visible(_)))
    {
        view.history.items.remove(index);
        view.history.omitted += 1;
        return true;
    }
    if !view.restored_history.items.is_empty() {
        view.restored_history.items.remove(0);
        view.restored_history.omitted += 1;
        return true;
    }
    // Newest-evaluation verdict rows shed one at a time with an exact count;
    // the summary line (passed count, blocking verdict, freshness) stays.
    if view.evaluation_rows_visible > 0 {
        view.evaluation_rows_visible -= 1;
        return true;
    }
    if view.evaluated_policy && view.evaluation_obligation_rows_visible > 0 {
        view.evaluation_obligation_rows_visible -= 1;
        return true;
    }
    // Blockers and prerequisites are already count/field bounded. Preserve
    // their blocking context; every successful shed must remove a real row.
    if view.children.pop().is_some() {
        return true;
    }
    // Summary refs are expendable whole rows, but their exact totals and
    // scoped navigation survive even when no ordinary child row remains.
    if let Some(groups) = &mut view.child_obligations
        && (groups.open_optional.items.pop().is_some()
            || groups.required_owed.items.pop().is_some())
    {
        return true;
    }
    // Keep the independently loaded latest note until the other note rows go.
    if let Some(index) = view.evidence_items.iter().rposition(|entry| {
        view.latest_evidence_item
            .as_ref()
            .is_none_or(|latest| latest.evidence != entry.evidence)
    }) {
        view.evidence_items.remove(index);
        return true;
    }
    if view.latest_evidence_item.take().is_some() {
        view.evidence_items.clear();
        return true;
    }
    false
}

/// Agent-detail work fields for `show`. Canonical ids, revision counters,
/// run bindings, and content hashes remain on the host-only core view.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowWorkSummary {
    pub(super) short_ref: String,
    pub(super) title: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) title_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) outcome_omitted: Option<usize>,
    pub(super) acceptance: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_omitted: Option<usize>,
    /// Criteria bound to typed host verification, by the positions above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) acceptance_bindings: Vec<crate::domain::AcceptanceBinding>,
    pub(super) kind: WorkItemKind,
    pub(super) priority: i32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) assigned_to: Option<String>,
    /// The evaluator mode this task pins, which a host reads to spawn the
    /// right evaluator; absent when the project policy alone decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) evaluation_mode: Option<crate::domain::AcceptanceEvaluationMode>,
    pub(super) lifecycle: WorkLifecycle,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) restored: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) superseded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_resolution: Option<super::child_obligations::ShowChildSuccessor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_requirement: Option<ChildRequirement>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowStatus {
    pub(super) work: ShowWorkSummary,
    pub(super) availability: WorkAvailability,
}

/// A relation row that preserves the agent's navigation vocabulary without
/// exposing the relation's canonical work identity.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowRelation {
    pub(super) short_ref: String,
    pub(super) title: String,
    pub(super) lifecycle: WorkLifecycle,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_resolution: Option<super::child_obligations::ShowChildSuccessor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_requirement: Option<ChildRequirement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prerequisite_state: Option<WorkPrerequisiteState>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowBlocker {
    /// The selector that names this blocker to `update --unblock --blocker`.
    pub(super) blocker: String,
    pub(super) kind: WorkBlockerKind,
    pub(super) detail: String,
    /// The exact command that clears this blocker. It is admitted or refused
    /// when it runs, like any clear; printing it grants nothing.
    pub(super) unblock: String,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The exact number of active blockers: the count taken before the bounded
/// prefix, and never fewer than the rows the view holds.
fn active_blocker_total(view: &WorkFocusView) -> usize {
    view.blocker_count.max(view.blockers.len())
}

/// Each visible active blocker with its selector and the exact command that
/// clears it, whoever reads it: the clear is admitted or refused when it runs.
fn show_blockers(view: &WorkFocusView) -> Vec<ShowBlocker> {
    view.blockers
        .iter()
        .map(|blocker| ShowBlocker {
            blocker: crate::work_service::blocker_selector::encode(&blocker.blocker_id),
            kind: blocker.kind,
            detail: blocker.detail.clone(),
            unblock: super::handlers::unblock_command(
                &view.status.work.short_ref,
                &blocker.blocker_id,
            ),
        })
        .collect()
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowHandoff {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowNote {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) gate: Option<ShowGate>,
    pub(super) kind: WorkEvidenceKind,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) non_holder: bool,
    pub(super) summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<String>,
    pub(super) created_at: DateTime<Utc>,
    /// A native verification record's typed result, beside its summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) verification_result: Option<crate::domain::VerificationResult>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowGate {
    pub(super) name: String,
    pub(super) passed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowHistoryItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<usize>,
    pub(super) kind: String,
    pub(super) summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<String>,
    pub(super) created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowHistory {
    pub(super) total: usize,
    pub(super) omitted: usize,
    pub(super) items: Vec<ShowHistoryItem>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowDetachedFrom {
    #[serde(rename = "ref")]
    pub(super) work_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason_omitted: Option<usize>,
}

/// Newest acceptance evaluation on an open item, as `show` discloses it.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowEvaluation {
    pub(super) evaluation: String,
    pub(super) mode: &'static str,
    /// The evaluator as recorded: an asserted label, not verified identity.
    pub(super) evaluator: String,
    pub(super) work_revision: i64,
    pub(super) passed: usize,
    pub(super) criteria: usize,
    /// Why completion would treat the record as absent; omitted when fresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stale: Option<&'static str>,
    /// The source observation that decided the move the record reads stale
    /// for, when one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stale_observation: Option<crate::work_service::ShownDecidingObservation>,
    /// The evaluated source fingerprint, when the record carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id_summary: Option<crate::source::SourceIdSummary>,
    /// True when the policy requires source freshness and this read could
    /// not measure the source: `done` checks it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) source_checked_at_done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_recovery: Option<crate::AcceptanceSourceRecoveryCause>,
    /// A prefix of the verdict rows; the rest are counted, never dropped
    /// silently, and the complete record is the `full_detail` read.
    pub(super) verdicts: Vec<ShowVerdict>,
    pub(super) verdicts_omitted: usize,
    pub(super) full_detail: String,
    /// Record id of the carried failing evaluation this record acknowledged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) supersedes: Option<String>,
    /// The failing evaluation whose criteria were revised on this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) carried_failure: Option<ShowCarriedFailure>,
    /// The blocking evaluation a new one through the run's head would be
    /// refused for, as the refusal's own typed cause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reroll: Option<crate::domain::AcceptanceEvaluationAdmissionCause>,
}

/// A standing blocking evaluation as the refusal's typed cause, so a status
/// read and a refused record carry the same fields and discriminator.
pub(super) fn reroll_cause(
    status: &crate::storage::AcceptanceEvaluationStatus,
) -> Option<crate::domain::AcceptanceEvaluationAdmissionCause> {
    status
        .reroll
        .clone()
        .map(crate::domain::AcceptanceEvaluationAdmissionCause::Reroll)
}

/// The text line that discloses a standing blocking evaluation.
pub(super) fn reroll_line(cause: &crate::domain::RerollAdmissionCause) -> String {
    format!(
        "  re-roll refused: {} on criterion {} stands, with no new evidence after position {} through {}; record new evidence, then evaluate on a basis that includes it",
        cause.verdict.word(),
        cause.criterion,
        cause.after_position,
        cause.through_position
    )
}

/// A failing evaluation whose criteria were revised after it, as `show`
/// discloses it: the next evaluation sees it, and after the executor's
/// revision must name it with `--supersedes`.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowCarriedFailure {
    /// The failing evaluation's record id.
    pub(super) evaluation: String,
    /// `executor` or `planner`.
    pub(super) revised_by: &'static str,
    /// The work revision whose criteria it judged.
    pub(super) judged_revision: i64,
    /// How many of its verdicts did not pass.
    pub(super) failing: usize,
    /// Whether the next evaluation must name it.
    pub(super) supersedes_required: bool,
}

pub(super) fn show_carried_failure(carried: &crate::domain::CarriedFailure) -> ShowCarriedFailure {
    ShowCarriedFailure {
        evaluation: carried.evaluation.as_str().to_owned(),
        revised_by: carried.revised_by.word(),
        judged_revision: carried.judged_revision,
        failing: carried.blocking.len(),
        supersedes_required: carried.revised_by == crate::domain::CarriedFailureReviser::Executor,
    }
}

/// The text line that discloses a carried failure.
pub(super) fn carried_failure_line(carried: &ShowCarriedFailure) -> String {
    let next = if carried.supersedes_required {
        "the next evaluation must name it, from an evaluator that never held the run"
    } else {
        "the next evaluation sees it and may name it"
    };
    format!(
        "  carried failure: evaluation {} did not pass {} of the criteria at revision {}, which the {} has since revised; {next}: --supersedes {}",
        carried.evaluation,
        carried.failing,
        carried.judged_revision,
        carried.revised_by,
        carried.evaluation
    )
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowVerdict {
    pub(super) position: usize,
    pub(super) verdict: &'static str,
    pub(super) basis: &'static str,
    pub(super) citations: usize,
}

/// The evaluator of one record as an attributed label: asserted context, at
/// the assurance it was recorded with.
fn evaluator_label(
    evaluator: &crate::domain::ActorContext,
    identity: DisplayIdentity<'_>,
) -> String {
    actor_label(
        &identity.author(
            &evaluator.actor_id,
            &evaluator.actor_kind,
            evaluator.session_id.as_ref(),
        ),
        evaluator.attribution_context(),
    )
}

/// `MODE P/N pass, fresh|stale: REASON`: the evaluation summary `next` and
/// `show` share.
pub(super) fn evaluation_summary(status: &crate::storage::AcceptanceEvaluationStatus) -> String {
    let record = &status.record;
    let passed = record
        .verdicts
        .iter()
        .filter(|verdict| verdict.verdict == crate::AcceptanceVerdict::Pass)
        .count();
    let freshness = match status.stale {
        None => "fresh".to_owned(),
        Some(reason) => format!("stale: {}", reason.word()),
    };
    format!(
        "{} {passed}/{} pass, {freshness}{}",
        record.mode.word(),
        record.verdicts.len(),
        if status.reroll.is_some() {
            "; re-roll needs new evidence"
        } else {
            ""
        }
    )
}

/// Where a sealed acceptance vector came from, as one `done`/`show` line.
pub(super) fn acceptance_provenance_line(
    provenance: Option<&crate::work_service::WorkAcceptanceProvenance>,
    identity: DisplayIdentity<'_>,
) -> String {
    use crate::work_service::WorkAcceptanceProvenance;
    match provenance {
        None => {
            "acceptance: provenance unavailable (completion provenance could not be established)"
                .into()
        }
        Some(WorkAcceptanceProvenance::SelfAsserted) => "acceptance: self-asserted".into(),
        Some(WorkAcceptanceProvenance::Evaluated(details)) => format!(
            "acceptance: evaluated ({}; recorded under {} identity) by {}",
            details.mode.word(),
            assurance_word(details.assurance),
            evaluator_label(&details.evaluator, identity)
        ),
    }
}

/// The same provenance as structured receipt data.
pub(super) fn acceptance_provenance_value(
    provenance: Option<&crate::work_service::WorkAcceptanceProvenance>,
    identity: DisplayIdentity<'_>,
) -> serde_json::Value {
    use crate::work_service::WorkAcceptanceProvenance;
    match provenance {
        None => serde_json::json!({ "provenance": "unavailable" }),
        Some(WorkAcceptanceProvenance::SelfAsserted) => {
            serde_json::json!({ "provenance": "self_asserted" })
        }
        Some(WorkAcceptanceProvenance::Evaluated(details)) => serde_json::json!({
            "provenance": "evaluated",
            "evaluation": details.evaluation,
            "mode": details.mode.word(),
            "assurance": assurance_word(details.assurance),
            "evaluator": evaluator_label(&details.evaluator, identity),
            "evaluator_model": details.evaluator_model,
        }),
    }
}

/// What a completed item's landing is called when its seal records none.
pub(super) const NO_LANDING_RECORDED: &str = "no landing recorded";

/// Where a completed item's work landed, as one `done`/`show` line. An
/// `unavailable` reason means the seal was not read, which says nothing about
/// whether it records a landing.
pub(super) fn landing_line(
    landing: Option<&crate::domain::CompletionLanding>,
    unavailable: Option<&str>,
) -> String {
    if let Some(reason) = unavailable {
        return format!("landing: unavailable ({reason})");
    }
    let Some(landing) = landing else {
        return format!("landing: {NO_LANDING_RECORDED}");
    };
    // Every stored text passes the terminal text policy: a seal written
    // around validation must not reach the terminal raw. The installed build
    // is shown in full with what it is worth: the agent's word, unchecked.
    let installed = landing.installed_build.as_deref().map_or_else(
        || format!(", {}", crate::domain::NO_INSTALLED_BUILD_RECORDED),
        |build| {
            format!(
                ", installed build {} ({})",
                super::terminal_safe_line(build),
                crate::domain::INSTALLED_BUILD_ASSERTED
            )
        },
    );
    format!(
        "landing: {} on {}/{}, pushed {}{installed}",
        super::terminal_safe_line(&landing.commit),
        super::terminal_safe_line(&landing.remote),
        super::terminal_safe_line(&landing.branch),
        landing.pushed_at.to_rfc3339(),
    )
}

/// The same landing as structured receipt data: the record with what its
/// installed build is worth, the words that say none was recorded, or why it
/// could not be read.
pub(super) fn landing_value(
    landing: Option<&crate::domain::CompletionLanding>,
    unavailable: Option<&str>,
) -> serde_json::Value {
    if let Some(reason) = unavailable {
        return serde_json::Value::String(format!("unavailable ({reason})"));
    }
    landing.map_or_else(
        || serde_json::Value::String(NO_LANDING_RECORDED.into()),
        |landing| {
            let mut value = serde_json::json!(landing);
            value["installed_build_assurance"] =
                serde_json::Value::String(landing.installed_build_assurance().into());
            value
        },
    )
}

fn assurance_word(assurance: crate::domain::AssuranceLevel) -> String {
    serde_json::to_value(assurance)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// What a bound criterion says beside its text: the verification kind the
/// host must observe, and whether an exact check is required.
pub(super) fn binding_note(requirement: &crate::domain::VerificationRequirement) -> String {
    let kind = match requirement.check_kind {
        crate::domain::VerificationKind::Test => "test",
        crate::domain::VerificationKind::Build => "build",
        crate::domain::VerificationKind::Lint => "lint",
        crate::domain::VerificationKind::Review => "review",
        crate::domain::VerificationKind::Acceptance => "acceptance",
    };
    if requirement.check_fingerprint.is_some() {
        format!("  [requires host {kind} verification of one exact check]")
    } else {
        format!("  [requires host {kind} verification]")
    }
}

pub(super) fn show_evaluation(
    status: &crate::storage::AcceptanceEvaluationStatus,
    visible: usize,
    work_ref: &str,
    identity: DisplayIdentity<'_>,
) -> ShowEvaluation {
    let record = &status.record;
    let visible = visible.min(record.verdicts.len());
    ShowEvaluation {
        evaluation: status.evaluation.as_str().to_owned(),
        mode: record.mode.word(),
        evaluator: evaluator_label(&record.evaluator, identity),
        work_revision: record.work_revision,
        passed: record
            .verdicts
            .iter()
            .filter(|verdict| verdict.verdict == crate::AcceptanceVerdict::Pass)
            .count(),
        criteria: record.verdicts.len(),
        stale: status.stale.map(crate::AcceptanceStaleReason::word),
        stale_observation: status.stale_observation.as_ref().map(|observation| {
            crate::work_service::ShownDecidingObservation::new(observation, &identity)
        }),
        source_fingerprint: record
            .source_basis
            .as_ref()
            .and_then(|basis| basis.legacy_fingerprint().map(str::to_owned)),
        source_id_summary: record
            .source_basis
            .as_ref()
            .and_then(|basis| basis.source_id().map(crate::source::SourceId::summary)),
        source_checked_at_done: status.source_checked_at_done,
        source_recovery: status
            .source_recovery
            .as_deref()
            .map(crate::work_service::shown_source_recovery),
        verdicts: record
            .verdicts
            .iter()
            .take(visible)
            .enumerate()
            .map(|(index, verdict)| ShowVerdict {
                position: index + 1,
                verdict: verdict.verdict.word(),
                basis: verdict.basis.word(),
                citations: verdict.evidence.len(),
            })
            .collect(),
        verdicts_omitted: record.verdicts.len() - visible,
        full_detail: super::mutation::full_contract(work_ref),
        supersedes: record.supersedes.as_ref().map(|id| id.as_str().to_owned()),
        carried_failure: status.carried_failure.as_ref().map(show_carried_failure),
        reroll: reroll_cause(status),
    }
}

/// One summary line plus one line per visible criterion with the newest
/// verdict; omitted rows are counted and the complete read is named.
fn evaluation_lines(
    status: &crate::storage::AcceptanceEvaluationStatus,
    visible: usize,
    work_ref: &str,
    identity: DisplayIdentity<'_>,
) -> Vec<String> {
    let projected = show_evaluation(status, visible, work_ref, identity);
    let freshness = match projected.stale {
        None => "fresh".to_owned(),
        Some(reason) => format!("stale: {reason}"),
    };
    let mut lines = vec![format!(
        "evaluation: {} {} by {} — {}/{} pass, {freshness}; evaluated revision {}",
        projected.mode,
        &projected.evaluation[..12],
        super::terminal_safe_line(&projected.evaluator),
        projected.passed,
        projected.criteria,
        projected.work_revision
    )];
    if let Some(summary) = &projected.source_id_summary {
        lines.push(format!(
            "  {}{}",
            super::terminal_safe_line(&summary.description()),
            if projected.source_checked_at_done {
                if status.record.registered_input_decision.is_some() {
                    "; source currency checked at done"
                } else {
                    "; present --source-id-file at done"
                }
            } else {
                ""
            }
        ));
    }
    if let Some(fingerprint) = &projected.source_fingerprint {
        lines.push(format!(
            "  source fingerprint: {}{}",
            super::terminal_safe_line(fingerprint),
            if projected.source_checked_at_done {
                if status.record.registered_input_decision.is_some() {
                    "; source currency checked at done"
                } else {
                    "; source currency checked at done; a new evaluation may be needed"
                }
            } else {
                ""
            }
        ));
    }
    if let Some(superseded) = &projected.supersedes {
        lines.push(format!("  supersedes the carried failure {superseded}"));
    }
    if let Some(observation) = &projected.stale_observation {
        lines.push(format!("  {}", observation.line(super::terminal_safe_line)));
    }
    if let Some(source) = &projected.source_recovery {
        lines.push(format!(
            "  {}",
            crate::work_service::source_recovery_remedy(source)
        ));
    }
    if let Some(carried) = &projected.carried_failure {
        lines.push(carried_failure_line(carried));
    }
    if let Some(cause) = &status.reroll {
        lines.push(reroll_line(cause));
    }
    for (verdict, record) in projected.verdicts.iter().zip(&status.record.verdicts) {
        lines.push(format!(
            "  {}. {} ({}) {}",
            verdict.position,
            verdict.verdict,
            verdict.basis,
            super::terminal_safe_line(&super::short(&record.rationale))
        ));
    }
    if projected.verdicts_omitted > 0 {
        lines.push(format!(
            "  ({} more verdicts not shown; {})",
            projected.verdicts_omitted,
            super::terminal_command(&projected.full_detail)
        ));
    }
    lines
}

/// Terse projection shared by CLI `show --json` and the agent-facing MCP
/// tool. The rich [`WorkFocusView`] remains available through `work core
/// focus` for hosts that need authority and integrity fields.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowReceiptValue {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) completion_origin_error_class: Option<String>,
    /// Shared task text; its editor is not recorded by the exchange format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) revised_completion_text: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) revised_completion_text_error_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sealed_source: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<ShowSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_error_class: Option<&'static str>,
    /// Explicit read-concurrency token, not read-side state or authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_basis: Option<i64>,
    /// The open item's only criterion is still its title placeholder,
    /// `"<title> is done"`, which no evaluator can judge.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) acceptance_placeholder: bool,
    /// The open item's criteria that carry no evidence link yet under a
    /// self-asserted policy, so completion would seal them unlinked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) unlinked_criteria: Option<super::acceptance::UnlinkedCriteria>,
    /// Run-feed position an evaluator passes back as `--evidence-basis`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) evidence_basis: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_evaluation: Option<ShowEvaluation>,
    /// Agent-safe obligation guidance for the host's evaluation request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) evaluation_obligations: Option<super::evaluation_guidance::EvaluationObligations>,
    /// Obligations still stored as open on a run that has finished: history
    /// read as stored, which owes nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) historical_open_obligations: Option<usize>,
    /// Where a completed item's sealed acceptance came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance: Option<serde_json::Value>,
    /// Where a completed item's work landed, or that none was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) landing: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_evidence: Option<super::acceptance::AcceptanceEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_evidence_unavailable: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) acceptance_evidence_error_class: Option<&'static str>,
    /// Source changes no matching passing test followed, recorded instead of
    /// verified.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) untested_changes: Vec<crate::UntestedSourceChange>,
    /// Untested source changes the bounded page counts but does not name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) untested_changes_omitted: Option<usize>,
    /// Source changes captured in another workspace before the claim's
    /// named root, displaced rather than verified or waived.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) foreign_workspace_changes: Vec<crate::DisplacedSourceChange>,
    /// Displaced source changes the bounded page counts but does not name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) foreign_workspace_changes_omitted: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_status: Option<crate::work_service::WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status_observation: Option<crate::work_service::WorkCurrentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) external_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_lifecycle: Option<WorkLifecycle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) blocking_ancestor: Option<super::receipts::ShownBlockingAncestor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detached_from: Option<ShowDetachedFrom>,
    pub(super) status: ShowStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) held_until: Option<DateTime<Utc>>,
    /// The reading session's selected focus (a short ref, or null for none),
    /// a navigation fact stated apart from the item's holder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) session_focus: Option<serde_json::Value>,
    pub(super) children: Vec<ShowRelation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) children_omitted: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) children_navigation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) child_obligations: Option<ShowChildObligations>,
    pub(super) prerequisites: Vec<ShowRelation>,
    pub(super) handoffs: Vec<ShowHandoff>,
    pub(super) blockers: Vec<ShowBlocker>,
    /// Exact number of active blockers, shown or not.
    #[serde(skip_serializing_if = "is_zero")]
    pub(super) blockers_total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) blockers_omitted: Option<usize>,
    pub(super) notes: Vec<ShowNote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) notes_omitted: Option<usize>,
    pub(super) history: ShowHistory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) restored_history: Option<ShowHistory>,
    pub(super) allowed_next: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) omissions: Vec<WorkSectionOmission>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ShowSource {
    source_key: crate::domain::WorkSourceKey,
    notice_count: usize,
    notices_omitted: usize,
    latest_notice_at: Option<DateTime<Utc>>,
    detail: String,
}

fn children_all_navigation(parent_ref: &str) -> String {
    format!("engram work ls --under {parent_ref} --all")
}

fn source_detail(source: &crate::domain::WorkSourceKey) -> String {
    super::terminal_command(&format!(
        "engram import lookup -- {} {}",
        super::listing::shell_quote(&source.adapter_kind),
        super::listing::shell_quote(&source.canonical_ref)
    ))
}

pub(super) fn live(claim: &WorkClaim, now: DateTime<Utc>) -> bool {
    claim.state == WorkClaimState::Active && claim.expires_at > now
}

pub(super) fn optional_child_requirement(
    requirement: ChildRequirement,
) -> Option<ChildRequirement> {
    (requirement == ChildRequirement::Optional).then_some(requirement)
}

pub(super) fn show_relation(item: &WorkItemSummary) -> ShowRelation {
    ShowRelation {
        short_ref: item.short_ref.clone(),
        title: item.title.clone(),
        lifecycle: item.lifecycle,
        child_resolution: super::child_obligations::ShowChildSuccessor::for_work(item),
        child_requirement: optional_child_requirement(item.child_requirement),
        prerequisite_state: item.prerequisite_state,
    }
}

/// The source changes on `page` that no matching passing test followed.
pub(super) fn untested_changes(
    page: &crate::WorkObligationPage,
) -> Vec<crate::UntestedSourceChange> {
    page.items
        .iter()
        .filter_map(|item| item.untested_change.clone())
        .collect()
}

/// How many untested source changes on the run `page` counts but does not
/// name.
pub(super) fn untested_changes_omitted(page: &crate::WorkObligationPage) -> usize {
    page.untested_total
        .saturating_sub(untested_changes(page).len())
}

/// How the host says it established a source change, for a line of text. It
/// is the host's word about its own method, never verification.
pub(super) fn source_change_detection_label(
    detection: Option<crate::SourceChangeDetection>,
) -> &'static str {
    match detection {
        None => "detection not reported",
        Some(crate::SourceChangeDetection::ContentComparison) => "host compared content revisions",
        Some(crate::SourceChangeDetection::AssumedMissingBaseline) => {
            "host assumed the change, no earlier revision"
        }
        Some(crate::SourceChangeDetection::WatcherOnly) => "host had file notifications only",
    }
}

/// How many obligations a historical page shows still stored as open: they
/// were opened after the run finished, so they are history, not owed work.
/// `None` on a page of a live run, or when there are none.
pub(super) fn historical_open_obligations(page: &crate::WorkObligationPage) -> Option<usize> {
    let open = page
        .items
        .iter()
        .filter(|item| item.state == crate::WorkObligationState::Open)
        .count();
    (page.historical && open > 0).then_some(open)
}

/// The line a historical page adds for obligations still stored as open.
pub(super) fn historical_obligation_line(page: &crate::WorkObligationPage) -> Option<String> {
    historical_open_obligations(page).map(|open| {
        format!(
            "obligations: historical (run completed); {open} shown still recorded open, opened after the run finished; nothing is owed"
        )
    })
}

/// One line per source change on `page` that no matching passing test
/// followed, then the exact count of those the bounded page leaves out.
pub(super) fn untested_change_lines(page: &crate::WorkObligationPage) -> Vec<String> {
    let mut lines = untested_changes(page)
        .iter()
        .map(|change| {
            let revision = change.source_revision.as_deref().map_or_else(
                || change.source_id_summary.as_ref().map_or_else(
                    || "no recorded source revision".to_owned(),
                    crate::source::SourceIdSummary::description),
                |revision| format!("source revision {}", super::terminal_safe_line(revision)),
            );
            let detection = source_change_detection_label(change.reported_source_change);
            format!(
                "untested source change: {} ({revision}; {detection}); no matching passing test followed it",
                super::terminal_safe_line(&change.observation_id)
            )
        })
        .collect::<Vec<_>>();
    let omitted = untested_changes_omitted(page);
    if omitted > 0 {
        lines.push(format!(
            "untested source changes: {omitted} more not shown ({} in total)",
            page.untested_total
        ));
    }
    lines
}

/// The source changes on `page` a named root displaced: captured in another
/// workspace before the claim's root, disclosed rather than verified. A change
/// several rules opened obligations for is named once, by its record id as the
/// page's `displaced_total` counts it, never by its shortened host label.
pub(super) fn displaced_changes(
    page: &crate::WorkObligationPage,
) -> Vec<crate::DisplacedSourceChange> {
    let mut named = Vec::new();
    let mut changes = Vec::new();
    for item in &page.items {
        let Some(change) = item.displaced_change.as_ref() else {
            continue;
        };
        if !named.contains(&&item.triggering_observation) {
            named.push(&item.triggering_observation);
            changes.push(change.clone());
        }
    }
    changes
}

/// How many displaced source changes on the run `page` counts but does not
/// name.
pub(super) fn displaced_changes_omitted(page: &crate::WorkObligationPage) -> usize {
    page.displaced_total
        .saturating_sub(displaced_changes(page).len())
}

/// One line per source change on `page` a named root displaced, then the
/// exact count of those the bounded page leaves out.
pub(super) fn displaced_change_lines(page: &crate::WorkObligationPage) -> Vec<String> {
    let mut lines = displaced_changes(page)
        .iter()
        .map(|change| {
            format!(
                "foreign workspace change: {} (workspace {}; {}); captured before the named root, displaced and not verified",
                super::terminal_safe_line(&change.observation_id),
                super::terminal_safe_line(&change.workspace_id),
                change.source_revision.as_deref().map_or_else(
                    || change.source_id_summary.as_ref().map_or_else(
                        || "no recorded source".to_owned(), crate::source::SourceIdSummary::description),
                    |revision| format!("source revision {}", super::terminal_safe_line(revision)))
            )
        })
        .collect::<Vec<_>>();
    let omitted = displaced_changes_omitted(page);
    if omitted > 0 {
        lines.push(format!(
            "foreign workspace changes: {omitted} more not shown ({} in total)",
            page.displaced_total
        ));
    }
    lines
}

fn acceptance_unavailable(view: &WorkFocusView) -> Option<&'static str> {
    if view.acceptance_evidence.is_some() {
        None
    } else if view.completed_by_record {
        Some(super::acceptance::RESTORED_UNAVAILABLE)
    } else {
        view.acceptance_evidence_error_class
            .map(|_| super::acceptance::REPLAY_UNAVAILABLE)
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the terse text projection renders each bounded focus section in display order"
)]
pub(super) fn show_lines(
    view: &WorkFocusView,
    holder: Holder<'_>,
    identity: DisplayIdentity<'_>,
    now: DateTime<Utc>,
) -> Vec<String> {
    let work = &view.status.work;
    let mut lines = vec![show_item_line(
        &view.status,
        holder,
        view.completed_by_record,
        identity,
        now,
    )];
    if let Some(text) = &view.revised_completion_text {
        lines.push(format!(
            "completion text (shared edit; editor not recorded): {}",
            short(text)
        ));
    }
    if let Some(class) = &view.completion_origin_error_class {
        lines.push(format!(
            "completion origin: unavailable (diagnostic class: {class})"
        ));
    }
    if let Some(class) = &view.revised_completion_text_error_class {
        lines.push(format!(
            "completion text: unavailable (diagnostic class: {class})"
        ));
    }
    if view.title_truncated {
        lines.push(format!(
            "title: {} UTF-8 bytes stored; {}",
            view.title_stored_bytes,
            super::terminal_command(&super::mutation::full_contract(&work.short_ref))
        ));
    }
    lines.push(view.parent.as_ref().map_or_else(
        || "parent: root".into(),
        |parent| {
            format!(
                "parent: {} \"{}\" ({}), {}",
                parent.short_ref,
                short(&parent.title),
                lifecycle_word(parent.lifecycle),
                match work.child_requirement {
                    ChildRequirement::Required => "required",
                    ChildRequirement::Optional => "optional",
                }
            )
        },
    ));
    // Selection is not ownership: the headline says who holds this item,
    // this line which item the reading session has selected.
    if let Some(focus) = &view.session_focus {
        lines.push(match focus {
            SessionFocus::Item(focused) if *focused == work.short_ref => {
                "session focus: this item (selection only; the holder is stated above)".into()
            }
            SessionFocus::Item(focused) => format!("session focus: {focused}, not this item"),
            SessionFocus::Nothing => "session focus: none".into(),
        });
    }
    if let Some(status) = &work.current_status {
        lines.extend(super::status_text_lines(
            &work.short_ref,
            status,
            "status",
            "",
        ));
    } else {
        lines.push("status: none recorded by the current owner".into());
    }
    if let Some(peer) = &work.status_observation {
        lines.extend(super::status_text_lines(
            &work.short_ref,
            peer,
            "peer status observation",
            "",
        ));
    }
    let mut facts = vec![
        format!("kind: {}", kind_word(work.kind)),
        format!("priority: {}", work.priority),
    ];
    if let Some(external) = &work.external_ref {
        facts.push(format!("external: {}", super::terminal_safe_line(external)));
    }
    if !work.labels.is_empty() {
        facts.push(format!(
            "labels: {}",
            work.labels
                .iter()
                .map(|label| super::terminal_safe_line(label))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(assignee) = &work.assigned_to {
        facts.push(format!("assignee: {}", identity.actor(assignee)));
    }
    if let Some(mode) = work.evaluation_mode {
        facts.push(format!("evaluation mode: {}", mode.word()));
    }
    lines.push(facts.join("  "));
    if let Some(replacement) = work.superseded_by {
        lines.push(format!("successor: {}", short_ref_for_work_id(replacement)));
    }
    if let Some(resolution) = super::child_obligations::ShowChildSuccessor::for_work(work) {
        lines.push(resolution.line());
        if let Some(remedy) = resolution.remedy {
            lines.push(format!("  {remedy}"));
        }
    }
    if let Some(origin) = &view.detached_from {
        if origin.reason_truncated {
            lines.push(format!(
                "detached from: {} (1 detach reason not shown)",
                origin.work_ref
            ));
        } else {
            lines.push(format!(
                "detached from: {} — {}",
                origin.work_ref,
                super::terminal_safe_line(&origin.reason)
            ));
        }
    }
    if let Some(class) = view.source_error_class {
        lines.push(format!("source disclosure unavailable: {class}"));
    }
    if let Some(source) = &view.source {
        let mut line = format!(
            "source: {} / {}",
            super::terminal_safe_line(&source.source_key.adapter_kind),
            super::terminal_safe_line(&source.source_key.canonical_ref)
        );
        if source.notice_count > 0 {
            let _ = write!(
                line,
                "; {} change notices ({} older not shown); local work not changed by notices",
                source.notice_count,
                source.notice_count.saturating_sub(1)
            );
        }
        lines.push(line);
        if let Some(notice) = &source.latest_notice {
            lines.push(format!(
                "latest source notice: {}",
                clock(notice.recorded_at, now)
            ));
        }
        lines.push(format!(
            "source detail: {}",
            source_detail(&source.source_key)
        ));
    }
    if let Some(bytes) = view.outcome_omitted_bytes {
        lines.push(format!(
            "outcome: {bytes} UTF-8 bytes omitted; {}",
            super::terminal_command(&super::mutation::full_contract(&work.short_ref))
        ));
    } else {
        lines.push(format!(
            "outcome: {}",
            super::terminal_safe_line(&view.outcome)
        ));
    }
    // A completed item says where its sealed acceptance came from, and names
    // the error class when that read failed.
    if work.lifecycle == WorkLifecycle::Completed {
        if let Some(diagnostic) = &view.sealed_source {
            lines.extend(
                super::sealed_source::SourceDiagnostic::terse(diagnostic, &work.short_ref).lines,
            );
        }
        lines.push(acceptance_provenance_line(
            view.acceptance_provenance.as_ref(),
            identity,
        ));
        if let Some(class) = view.acceptance_provenance_error_class {
            lines.push(format!("  diagnostic class: {class}"));
        }
        lines.push(landing_line(
            view.landing.as_ref(),
            view.landing_unavailable,
        ));
    } else {
        lines.push("acceptance:".into());
    }
    if let Some(basis) = view.acceptance_basis {
        // Under an evaluated policy done refuses explicit links and seals the
        // evaluation's citations; the basis is what evaluate takes.
        lines.push(if view.evaluated_policy {
            format!(
                "  acceptance basis: {basis} (evaluated: done takes no --link; pass --acceptance-basis with evaluate)"
            )
        } else {
            format!(
                "  acceptance basis: {basis} (pass --link-basis with --link)"
            )
        });
        if let Some(position) = view.evidence_basis {
            lines.push(format!(
                "  evidence basis: {position} (pass --evidence-basis with evaluate)"
            ));
        }
    }
    for (position, criterion) in work.acceptance.iter().enumerate() {
        let safe = super::terminal_data_block(criterion);
        let bound = work
            .acceptance_bindings
            .iter()
            .find(|binding| binding.criterion == position + 1)
            .map(|binding| binding_note(&binding.requirement));
        let last = safe.split('\n').count().saturating_sub(1);
        for (index, line) in safe.split('\n').enumerate() {
            let prefix = if index == 0 {
                format!("  {}. ", position + 1)
            } else {
                "    ".into()
            };
            let suffix = if index == last {
                bound.as_deref().unwrap_or("")
            } else {
                ""
            };
            lines.push(format!("{prefix}{line}{suffix}"));
        }
    }
    if work.acceptance_count > work.acceptance.len() {
        // A bound criterion behind the fold still cannot pass on judgment.
        let hidden_bound = work
            .acceptance_bindings
            .iter()
            .filter(|binding| binding.criterion > work.acceptance.len())
            .count();
        let bound_note = if hidden_bound > 0 {
            format!(", {hidden_bound} requiring host verification")
        } else {
            String::new()
        };
        lines.push(format!(
            "  ({} more not shown{bound_note}); hidden criteria continue from position {} in the same numbering; {}",
            work.acceptance_count - work.acceptance.len(),
            work.acceptance.len() + 1,
            super::terminal_command(&super::mutation::full_contract(&work.short_ref))
        ));
    }
    if let Some(facts) = &view.acceptance_evidence {
        lines.extend(super::acceptance::AcceptanceEvidence::new(facts).lines());
    }
    if view.evaluated_policy
        && let Some(advisory) = super::evaluation_guidance::EvaluationObligations::from_page(
            &view.obligation_page,
            view.evidence_basis,
            view.evaluation_obligation_rows_visible,
        )
    {
        lines.extend(advisory.reminder_lines());
    }
    if let Some(evaluation) = &view.acceptance_evaluation {
        lines.extend(evaluation_lines(
            evaluation,
            view.evaluation_rows_visible,
            &work.short_ref,
            identity,
        ));
    }
    if let Some(explanation) = acceptance_unavailable(view) {
        lines.push(format!("criterion evidence: {explanation}"));
        if let Some(class) = view.acceptance_evidence_error_class {
            lines.push(format!("  diagnostic class: {class}"));
        }
    }
    lines.extend(untested_change_lines(&view.obligation_page));
    lines.extend(displaced_change_lines(&view.obligation_page));
    lines.extend(historical_obligation_line(&view.obligation_page));
    let blocker_total = active_blocker_total(view);
    if blocker_total > 0 {
        let omitted = blocker_total - view.blockers.len();
        let mut line = format!("blockers: {blocker_total} active");
        if omitted > 0 {
            let _ = write!(line, ", {omitted} not shown");
        }
        lines.push(line);
        for blocker in show_blockers(view) {
            lines.push(format!(
                "  - {} {}: {}",
                blocker.blocker,
                blocker_word(blocker.kind),
                super::terminal_safe_line(&blocker.detail)
            ));
            lines.push(format!("    clear: {}", blocker.unblock));
        }
    }
    let children_omitted = view.child_count.saturating_sub(view.children.len());
    if !view.children.is_empty() || children_omitted > 0 {
        let navigation = (children_omitted > 0).then(|| children_all_navigation(&work.short_ref));
        if view.children.is_empty() {
            let mut line = format!("children: {children_omitted} not shown");
            if let Some(command) = &navigation {
                let _ = write!(line, "; {command}");
            }
            lines.push(line);
        } else {
            let mut children = view
                .children
                .iter()
                .map(child_summary_line)
                .collect::<Vec<_>>()
                .join(", ");
            if children_omitted > 0 {
                let _ = write!(children, " (+{children_omitted} more)");
                if let Some(command) = &navigation {
                    let _ = write!(children, "; {command}");
                }
            }
            lines.push(format!("children: {children}"));
        }
    }
    if let Some(groups) = &view.child_obligations {
        lines.extend(ShowChildObligations::new(groups, view).lines());
    }
    if !view.prerequisites.is_empty() {
        lines.push(format!(
            "prerequisites: {}",
            view.prerequisites
                .iter()
                .map(|item| format!(
                    "{} \"{}\" ({})",
                    item.short_ref,
                    short(&item.title),
                    lifecycle_word(item.lifecycle)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for offer in view
        .handoffs
        .iter()
        .filter(|offer| offer.state == WorkHandoffState::Offered && offer.expires_at > now)
    {
        lines.push(format!(
            "handoff: offered by {} to {} until {}",
            identity.session(&offer.from),
            identity.session(&offer.to),
            clock(offer.expires_at, now)
        ));
    }
    if let Some(last) = view.latest_evidence_item.as_ref() {
        let by = last
            .display_actor_id
            .as_deref()
            .or(last.actor_id.as_deref())
            .map(|actor| {
                super::terminal_safe_line(&actor_label(
                    &identity.author(
                        actor,
                        last.display_actor_kind.as_deref().unwrap_or_default(),
                        last.display_actor_session_id.as_ref(),
                    ),
                    last.actor_context.as_deref(),
                ))
            });
        let result = last.verification_result.map_or_else(String::new, |result| {
            format!(
                " ({})",
                serde_json::to_value(result)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            )
        });
        lines.push(format!(
            "notes: {} recorded; latest {}{result}{}{}: \"{}\"",
            view.evidence_count,
            evidence_kind_word(last.evidence_kind),
            if last.non_holder { " (non-holder)" } else { "" },
            by.as_ref()
                .map_or_else(String::new, |actor| format!(" by {actor}")),
            super::short_note(&last.summary)
        ));
    }
    if view.restored_history.total > 0 {
        lines.push(format!(
            "restored history: {} entries",
            view.restored_history.total
        ));
        for entry in &view.restored_history.items {
            let actor = actor_label(
                &identity.author(
                    &entry.actor.actor_id,
                    &entry.actor.actor_kind,
                    entry.actor.session_id.as_ref(),
                ),
                entry.actor.attribution_context(),
            );
            lines.push(format!(
                "  - generation {} {} by {}: {}",
                entry.generation_index,
                super::terminal_safe_line(&entry.kind),
                actor,
                super::short_note(&entry.summary)
            ));
        }
        if view.restored_history.omitted > 0 {
            lines.push(format!(
                "  ({} earlier entries not shown)",
                view.restored_history.omitted
            ));
        }
    }
    lines
}

#[allow(
    clippy::too_many_lines,
    reason = "the safe structured projection explicitly allowlists every terse show section"
)]
pub(super) fn show_receipt_value(
    view: &WorkFocusView,
    holder: Holder<'_>,
    identity: DisplayIdentity<'_>,
    now: DateTime<Utc>,
) -> ShowReceiptValue {
    let work = &view.status.work;
    // The unlinked criteria are the holder's to answer, so only the holder's
    // show carries them; a peer's typical show stays as small as before.
    let unlinked_criteria = matches!(holder, Holder::You(_))
        .then(|| super::acceptance::UnlinkedCriteria::from_view(view))
        .flatten();
    let (holder, held_until) = match holder {
        Holder::You(expires_at) => (Some("you".into()), Some(expires_at)),
        Holder::Other(session, expires_at, _) => {
            (Some(identity.session(session)), Some(expires_at))
        }
        Holder::Nobody => (None, None),
    };
    let history: Vec<ShowHistoryItem> = view
        .history
        .items
        .iter()
        .filter_map(|change| match &change.delivery {
            WorkChangeProjection::Visible(summary) => Some(ShowHistoryItem {
                generation: None,
                kind: summary.change_kind.clone(),
                summary: change.history_display.as_ref().map_or_else(
                    || strip_kind_prefix(&summary.summary, &summary.change_kind),
                    |display| display.summary(false),
                ),
                by: summary.actor_id.as_deref().map(|actor| {
                    actor_label(
                        &change.display_producer.as_ref().map_or_else(
                            || identity.actor(actor),
                            |producer| producer.label(&identity),
                        ),
                        summary.actor_context.as_deref(),
                    )
                }),
                created_at: summary.created_at,
            }),
            WorkChangeProjection::Omitted(_) => None,
        })
        .collect();
    let hidden_history = view.history.items.len().saturating_sub(history.len());
    let restored_history = (view.restored_history.total > 0).then(|| ShowHistory {
        total: view.restored_history.total,
        omitted: view.restored_history.omitted,
        items: view
            .restored_history
            .items
            .iter()
            .map(|entry| ShowHistoryItem {
                generation: Some(entry.generation_index),
                kind: entry.kind.clone(),
                summary: entry.summary.clone(),
                by: Some(actor_label(
                    &identity.author(
                        &entry.actor.actor_id,
                        &entry.actor.actor_kind,
                        entry.actor.session_id.as_ref(),
                    ),
                    entry.actor.attribution_context(),
                )),
                created_at: entry.created_at,
            })
            .collect(),
    });
    let notes = show_notes(view, identity);
    ShowReceiptValue {
        completion_origin_error_class: view.completion_origin_error_class.clone(),
        revised_completion_text_error_class: view.revised_completion_text_error_class.clone(),
        revised_completion_text: view.revised_completion_text.as_ref().map(|text| {
            serde_json::json!({
            "text": super::short_with_limit(text, super::MAX_TEXT_LINE_BYTES),
            "stored_bytes": view.revised_completion_text_bytes.unwrap_or(text.len()),
                "source": "shared task text; editor not recorded"
            })
        }),
        source_error_class: view.source_error_class,
        source: view.source.as_ref().map(|source| ShowSource {
            source_key: source.source_key.clone(),
            notice_count: source.notice_count,
            notices_omitted: source.notice_count.saturating_sub(1),
            latest_notice_at: source
                .latest_notice
                .as_ref()
                .map(|notice| notice.recorded_at),
            detail: source_detail(&source.source_key),
        }),
        acceptance_basis: view.acceptance_basis,
        acceptance_placeholder: view.acceptance_placeholder.is_some(),
        unlinked_criteria,
        evidence_basis: view.evidence_basis,
        acceptance_evaluation: view.acceptance_evaluation.as_ref().map(|status| {
            show_evaluation(
                status,
                view.evaluation_rows_visible,
                &work.short_ref,
                identity,
            )
        }),
        evaluation_obligations: view
            .evaluated_policy
            .then(|| {
                super::evaluation_guidance::EvaluationObligations::from_page(
                    &view.obligation_page,
                    view.evidence_basis,
                    view.evaluation_obligation_rows_visible,
                )
            })
            .flatten(),
        sealed_source: view.sealed_source.as_ref().map(|diagnostic| {
            super::sealed_source::SourceDiagnostic::terse(diagnostic, &work.short_ref).value
        }),
        historical_open_obligations: historical_open_obligations(&view.obligation_page),
        // Completed items use one provenance shape. Missing or unreadable
        // completion evidence is unavailable, never inferred self-assertion.
        acceptance: match (
            view.acceptance_provenance.as_ref(),
            view.acceptance_provenance_error_class,
        ) {
            (Some(provenance), _) => Some(acceptance_provenance_value(Some(provenance), identity)),
            (None, Some(class)) => Some(serde_json::json!({
                "provenance": "unavailable",
                "error_class": class,
            })),
            (None, None) if work.lifecycle == WorkLifecycle::Completed => {
                Some(acceptance_provenance_value(None, identity))
            }
            _ => None,
        },
        landing: (work.lifecycle == WorkLifecycle::Completed)
            .then(|| landing_value(view.landing.as_ref(), view.landing_unavailable)),
        acceptance_evidence: view
            .acceptance_evidence
            .as_ref()
            .filter(|facts| facts.criteria_count > 0)
            .map(super::acceptance::AcceptanceEvidence::new),
        acceptance_evidence_unavailable: acceptance_unavailable(view),
        acceptance_evidence_error_class: acceptance_unavailable(view)
            .and(view.acceptance_evidence_error_class),
        untested_changes: untested_changes(&view.obligation_page),
        untested_changes_omitted: Some(untested_changes_omitted(&view.obligation_page))
            .filter(|omitted| *omitted > 0),
        foreign_workspace_changes: displaced_changes(&view.obligation_page),
        foreign_workspace_changes_omitted: Some(displaced_changes_omitted(&view.obligation_page))
            .filter(|omitted| *omitted > 0),
        current_status: work.current_status.clone(),
        status_observation: work.status_observation.clone(),
        external_ref: work.external_ref.clone(),
        parent_ref: view.parent.as_ref().map(|parent| parent.short_ref.clone()),
        parent_title: view.parent.as_ref().map(|parent| parent.title.clone()),
        parent_lifecycle: view.parent.as_ref().map(|parent| parent.lifecycle),
        blocking_ancestor: view
            .status
            .blocking_ancestor
            .as_ref()
            .map(super::receipts::ShownBlockingAncestor::from),
        detached_from: view.detached_from.as_ref().map(|origin| ShowDetachedFrom {
            work_ref: origin.work_ref.clone(),
            reason: (!origin.reason_truncated).then(|| origin.reason.clone()),
            reason_omitted: origin.reason_truncated.then_some(1),
        }),
        status: ShowStatus {
            work: ShowWorkSummary {
                short_ref: work.short_ref.clone(),
                title: work.title.clone(),
                title_truncated: view.title_truncated,
                title_bytes: view.title_truncated.then_some(view.title_stored_bytes),
                outcome: view
                    .outcome_omitted_bytes
                    .is_none()
                    .then(|| view.outcome.clone()),
                outcome_omitted: view.outcome_omitted_bytes,
                acceptance: work.acceptance.clone(),
                acceptance_omitted: (work.acceptance_count > work.acceptance.len())
                    .then(|| work.acceptance_count - work.acceptance.len()),
                acceptance_bindings: work.acceptance_bindings.clone(),
                kind: work.kind,
                priority: work.priority,
                labels: work.labels.clone(),
                assigned_to: work
                    .assigned_to
                    .as_deref()
                    .map(|actor| identity.actor(actor)),
                evaluation_mode: work.evaluation_mode,
                lifecycle: work.lifecycle,
                restored: work.restored,
                superseded_by: work.superseded_by.map(short_ref_for_work_id),
                child_resolution: super::child_obligations::ShowChildSuccessor::for_work(work),
                child_requirement: work.parent_id.map(|_| work.child_requirement),
            },
            availability: view.status.availability,
        },
        holder,
        held_until,
        session_focus: view.session_focus.as_ref().map(|focus| match focus {
            SessionFocus::Item(work_ref) => serde_json::Value::String(work_ref.clone()),
            SessionFocus::Nothing => serde_json::Value::Null,
        }),
        children: view
            .children
            .iter()
            .map(|item| {
                let mut relation = show_relation(item);
                if !view
                    .waivable_required_children
                    .iter()
                    .any(|candidate| candidate.short_ref == item.short_ref)
                    && let Some(resolution) = &mut relation.child_resolution
                {
                    resolution.remedy = None;
                }
                relation
            })
            .collect(),
        children_omitted: (view.child_count > view.children.len())
            .then(|| view.child_count - view.children.len()),
        children_navigation: (view.child_count > view.children.len())
            .then(|| children_all_navigation(&work.short_ref)),
        child_obligations: view
            .child_obligations
            .as_ref()
            .map(|groups| ShowChildObligations::new(groups, view)),
        prerequisites: view.prerequisites.iter().map(show_relation).collect(),
        handoffs: view
            .handoffs
            .iter()
            .filter(|offer| offer.state == WorkHandoffState::Offered && offer.expires_at > now)
            .map(|offer| ShowHandoff {
                from: identity.session(&offer.from),
                to: identity.session(&offer.to),
                expires_at: offer.expires_at,
            })
            .collect(),
        blockers: show_blockers(view),
        blockers_total: active_blocker_total(view),
        blockers_omitted: Some(active_blocker_total(view) - view.blockers.len())
            .filter(|omitted| *omitted > 0),
        notes_omitted: (view.evidence_count > notes.len())
            .then(|| view.evidence_count - notes.len()),
        notes,
        history: ShowHistory {
            total: view.history.total,
            omitted: view.history.omitted.saturating_add(hidden_history),
            items: history,
        },
        restored_history,
        allowed_next: view.allowed_next.clone(),
        omissions: view.omissions.clone(),
    }
}

fn show_evidence(view: &WorkFocusView) -> Vec<crate::work_service::WorkEvidenceSummary> {
    let mut notes = view.evidence_items.clone();
    if let Some(latest) = view.latest_evidence_item.as_ref() {
        if let Some(index) = notes
            .iter()
            .position(|note| note.evidence == latest.evidence)
        {
            notes.remove(index);
        } else if notes.len() == crate::work_service::MAX_FOCUS_RELATIONS {
            notes.pop();
        }
        notes.push(latest.clone());
    }
    notes
}

pub(super) fn show_notes(view: &WorkFocusView, identity: DisplayIdentity<'_>) -> Vec<ShowNote> {
    let mut notes = show_evidence(view);
    // Rows render in the item's dense root-work feed order, never by their
    // asserted timestamps. Only this output copy is sorted: which rows the page
    // keeps, and which it sheds for bytes, stays with the view.
    notes.sort_by_key(|note| note.root_position);
    notes
        .into_iter()
        .map(|note| ShowNote {
            gate: note.gate.map(|gate| ShowGate {
                name: gate.name,
                passed: gate.passed,
            }),
            kind: note.evidence_kind,
            non_holder: note.non_holder,
            summary: note.summary,
            refs: Vec::new(),
            by: note
                .display_actor_id
                .as_deref()
                .or(note.actor_id.as_deref())
                .map(|actor| {
                    actor_label(
                        &identity.author(
                            actor,
                            note.display_actor_kind.as_deref().unwrap_or_default(),
                            note.display_actor_session_id.as_ref(),
                        ),
                        note.actor_context.as_deref(),
                    )
                }),
            created_at: note.created_at,
            verification_result: note.verification_result,
        })
        .collect()
}

pub(super) fn show_item_line(
    status: &ReadyWorkSummary,
    holder: Holder<'_>,
    completed_by_record: bool,
    identity: DisplayIdentity<'_>,
    now: DateTime<Utc>,
) -> String {
    // Unlike the shared item_line used by lists, terse show deliberately
    // renders a peer holder as relative session identity and prints the
    // already-bounded 192-byte summary title in full, with terminal-safe
    // escaping instead of a second 96-byte ellipsis.
    let work = &status.work;
    let state = match holder {
        Holder::You(expires_at) => format!("held by you until {}", clock(expires_at, now)),
        Holder::Other(session, expires_at, _) => {
            format!(
                "held by {} until {}",
                identity.session(session),
                clock(expires_at, now)
            )
        }
        Holder::Nobody if completed_by_record => "completed (restored)".into(),
        Holder::Nobody => availability_words(status).to_owned(),
    };
    format!(
        "{} \"{}\" — {state}",
        work.short_ref,
        super::terminal_safe_line(&work.title)
    )
}

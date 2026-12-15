//! Shared projection helpers: text compaction, actor labels, bounded
//! summaries, evidence and obligation pages, and response-budget fitting.

use super::{
    ActorContext, AgentWorkSession, CompletionRecoverySnapshot, CompletionSeal, ControlWorkBinding,
    DateTime, MAX_ACCEPTANCE_ITEMS, MAX_ACTOR_CONTEXT_BYTES, MAX_AGENT_WORK_RESPONSE_BYTES,
    MAX_FOCUS_RELATIONS, MAX_LABEL_ITEMS, MAX_OBLIGATION_PAGE_BYTES, MAX_SUMMARY_BYTES,
    MemorySummary, ObjectId, ReadyWork, ReadyWorkSummary, RequiredChildWaiverCandidate,
    RestoredWorkEvidence, Serialize, SessionId, SqliteStore, StoreError, Utc, WorkClaim,
    WorkCompletionRecoveryCause, WorkDecomposition, WorkDecompositionChildSummary,
    WorkDecompositionSummary, WorkEvidence, WorkEvidenceKind, WorkEvidenceProjectionSummary,
    WorkEvidenceSummary, WorkFocusView, WorkGateEvidenceSummary, WorkHandoffOffer,
    WorkHandoffSummary, WorkId, WorkItem, WorkItemSummary, WorkLifecycle, WorkMemoryIndexEntry,
    WorkMutationReceipt, WorkNextSection, WorkNextView, WorkObligationGuidance, WorkObligationPage,
    WorkObligationResolution, WorkObligationState, WorkObligationSummary, WorkPrerequisiteState,
    WorkRun, WorkRunId, WorkRunSummary, WorkSectionOmission, WorkSectionOmissionReason,
    WorkSessionState, is_unsafe_rendered_text_char, validate_gate_evidence_payload,
};

pub(super) fn project_reconciliation(
    store: &SqliteStore,
    project: &crate::ProjectId,
    kind: &str,
    object: serde_json::Value,
) -> Result<super::WorkChangeProjection, StoreError> {
    let (work_id, actor, created_at, summary) = if kind == "task_sync_reconciliation_hold" {
        let hold: crate::task_sync::reconciliation::ReconciliationHold =
            serde_json::from_value(object)?;
        if hold.project_id != *project {
            return Err(StoreError::InvalidWorkProjection(
                "reconciliation hold delivery project differs".into(),
            ));
        }
        (
            None,
            hold.actor,
            hold.created_at,
            "Task reconciliation hold recorded; new affected admissions are fenced",
        )
    } else {
        let version: crate::task_sync::reconciliation::SharedImportVersion =
            serde_json::from_value(object)?;
        if version.project_id != *project {
            return Err(StoreError::InvalidWorkProjection(
                "shared version delivery project differs".into(),
            ));
        }
        (
            Some(version.task.id),
            version.actor,
            version.imported_at,
            "Imported shared task baseline advanced",
        )
    };
    Ok(super::WorkChangeProjection::Visible(
        super::WorkChangeSummary {
            schema_version: super::SCHEMA_VERSION,
            object_kind: kind.into(),
            work_id,
            work_ref: work_id
                .map(|id| store.get_work_item(id).map(|item| item.short_ref))
                .transpose()?,
            revision: None,
            change_kind: kind.into(),
            summary: summary.into(),
            actor_id: Some(compact_text(&actor.actor_id)),
            actor_context: projected_actor_context(&actor),
            created_at,
        },
    ))
}

/// A fixed diagnostic class, never an error body, path, hash, or actor text.
pub(crate) fn advisory_error_class(error: &StoreError) -> &'static str {
    match error {
        error if crate::storage::is_different_build_store_error(error) => "store_different_build",
        StoreError::InvalidWorkProjection(_) => "work_projection_invalid",
        StoreError::Sqlite(_) | StoreError::SqliteFile { .. } => "sqlite_error",
        StoreError::Json(_) => "stored_json_invalid",
        StoreError::ImmutableCollision(_)
        | StoreError::ObjectKindMismatch { .. }
        | StoreError::InvalidStoredKey(_) => "canonical_object_invalid",
        // Unclassified failures stay unavailable, not a corruption claim.
        _ => "store_error",
    }
}

pub(super) fn selected_work_next_sections(requested: &[WorkNextSection]) -> Vec<WorkNextSection> {
    let mut sections = if requested.is_empty() {
        vec![
            WorkNextSection::Focus,
            WorkNextSection::Ready,
            WorkNextSection::Catalog,
            WorkNextSection::Changes,
            WorkNextSection::Memories,
            WorkNextSection::Assigned,
            WorkNextSection::Participated,
        ]
    } else {
        requested.to_vec()
    };
    sections.sort_by_key(|section| match section {
        WorkNextSection::Focus => 0,
        WorkNextSection::Ready => 1,
        WorkNextSection::Catalog => 2,
        WorkNextSection::Changes => 3,
        WorkNextSection::Memories => 4,
        WorkNextSection::Assigned => 5,
        WorkNextSection::Participated => 6,
    });
    sections.dedup();
    sections
}

pub(super) fn agent_work_session(state: &WorkSessionState) -> AgentWorkSession {
    AgentWorkSession {
        project_id: state.project_id.clone(),
        session_id: state.session_id.clone(),
        focused_work_id: state.focused_work_id,
        confirmed_project_cursor: state.project_cursor,
        pending_delivery: state.tentative_project_cursor.is_some(),
        updated_at: state.updated_at,
    }
}

pub(super) fn compact_text(value: &str) -> String {
    compact_text_to(value, MAX_SUMMARY_BYTES)
}

pub(super) fn projected_actor_context(actor: &ActorContext) -> Option<String> {
    actor.attribution_context().map(str::to_owned)
}

pub(crate) fn actor_label(actor_id: &str, actor_context: Option<&str>) -> String {
    actor_context.map_or_else(
        || actor_id.to_owned(),
        |actor_context| format!("{actor_id} ({actor_context})"),
    )
}

pub(crate) fn terminal_safe_actor_label(actor_id: &str, actor_context: Option<&str>) -> String {
    let label = actor_label(actor_id, actor_context);
    let mut safe = String::with_capacity(label.len());
    for character in label.chars() {
        if is_unsafe_rendered_text_char(character) {
            safe.extend(character.escape_default());
        } else {
            safe.push(character);
        }
    }
    safe
}

/// Shared by every surface that accepts host-asserted actor context (the
/// work words, MCP, and the host-control connection), so one context is
/// retained identically whichever channel carried it.
pub(crate) fn normalize_actor_context(actor_context: Option<String>) -> (Option<String>, bool) {
    let Some(original) = actor_context else {
        return (None, false);
    };
    let mut stripped = String::with_capacity(original.len());
    let mut stripped_unsafe_run = false;
    for character in original.chars() {
        if is_unsafe_rendered_text_char(character) {
            stripped_unsafe_run = true;
            continue;
        }
        if stripped_unsafe_run {
            let previous_is_space = stripped
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
            if !stripped.is_empty() && !previous_is_space && !character.is_whitespace() {
                stripped.push(' ');
            }
            stripped_unsafe_run = false;
        }
        stripped.push(character);
    }
    let trimmed = stripped.trim();
    let mut end = trimmed.len().min(MAX_ACTOR_CONTEXT_BYTES);
    while !trimmed.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let normalized = trimmed[..end].trim_end();
    let changed = normalized != original;
    (
        (!normalized.is_empty()).then(|| normalized.to_owned()),
        changed,
    )
}

pub(super) fn compact_text_to(value: &str, max_bytes: usize) -> String {
    let value = value.trim();
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3).min(value.len());
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}...", &value[..end])
}

pub(super) fn work_item_summary(work: &WorkItem) -> WorkItemSummary {
    WorkItemSummary {
        current_status: None,
        status_observation: None,
        external_ref: work.external_ref.clone(),
        work_id: work.work_id,
        short_ref: work.short_ref.clone(),
        root_id: work.root_id,
        parent_id: work.parent_id,
        child_requirement: work.child_requirement,
        title: compact_text(&work.title),
        outcome: compact_text(&work.outcome),
        acceptance: work
            .acceptance
            .iter()
            .take(MAX_ACCEPTANCE_ITEMS)
            .map(|criterion| compact_text(criterion))
            .collect(),
        acceptance_count: work.acceptance.len(),
        acceptance_bindings: work.acceptance_bindings.clone(),
        kind: work.kind,
        priority: work.priority,
        labels: work
            .labels
            .iter()
            .take(MAX_LABEL_ITEMS)
            .map(|label| compact_text(label))
            .collect(),
        assigned_to: work.assigned_to.as_deref().map(compact_text),
        evaluation_mode: work.evaluation_mode,
        lifecycle: work.lifecycle,
        restored: work.restored,
        revision: work.revision,
        active_run_id: work.active_run_id,
        superseded_by: work.superseded_by,
        required_child_successor: None,
        prerequisite_state: None,
        updated_at: work.updated_at,
    }
}

pub(super) const fn child_lifecycle_is_unfinished(lifecycle: WorkLifecycle) -> bool {
    match lifecycle {
        WorkLifecycle::Open | WorkLifecycle::Proposed => true,
        WorkLifecycle::Completed | WorkLifecycle::Cancelled | WorkLifecycle::Superseded => false,
    }
}

pub(super) const fn child_lifecycle_priority(lifecycle: WorkLifecycle) -> u8 {
    if child_lifecycle_is_unfinished(lifecycle) {
        0
    } else {
        1
    }
}

fn work_item_summary_with_prerequisite_state(
    work: &WorkItem,
    state: WorkPrerequisiteState,
) -> WorkItemSummary {
    let mut summary = work_item_summary(work);
    summary.prerequisite_state = Some(state);
    summary
}

pub(super) fn bounded_prerequisite_summaries(
    prerequisites: Vec<(WorkItem, WorkPrerequisiteState)>,
    omitted_by_state: [usize; 3],
) -> (Vec<WorkItemSummary>, Vec<WorkSectionOmission>) {
    let reasons = [
        WorkSectionOmissionReason::DeadPrerequisiteCountLimit,
        WorkSectionOmissionReason::PendingPrerequisiteCountLimit,
        WorkSectionOmissionReason::SatisfiedPrerequisiteCountLimit,
    ];
    let omissions = reasons
        .into_iter()
        .zip(omitted_by_state)
        .filter_map(|(reason, omitted_count)| {
            (omitted_count != 0).then_some(WorkSectionOmission {
                section: WorkNextSection::Focus,
                reason,
                omitted_count,
            })
        })
        .collect();
    let summaries = prerequisites
        .into_iter()
        .map(|(work, state)| work_item_summary_with_prerequisite_state(&work, state))
        .collect();
    (summaries, omissions)
}

pub(super) fn ready_work_summary(status: ReadyWork) -> ReadyWorkSummary {
    let blocker_count = status.blockers.len();
    ReadyWorkSummary {
        work: work_item_summary(&status.work),
        availability: status.availability,
        blocking_parent: status.blocking_parent,
        blocking_ancestor: status.blocking_ancestor,
        reason_codes: status.reason_codes,
        why: status
            .why
            .into_iter()
            .take(MAX_FOCUS_RELATIONS)
            .map(|reason| compact_text(&reason))
            .collect(),
        blocked_by: status
            .blocked_by
            .into_iter()
            .take(MAX_FOCUS_RELATIONS)
            .collect(),
        blocker_count,
    }
}

pub(super) fn work_run_summary(run: &WorkRun) -> WorkRunSummary {
    WorkRunSummary {
        root_execution_id: run.root_execution_id,
        work_id: run.work_id,
        run_id: run.run_id,
        generation: run.generation,
        executor: run.executor.clone(),
        state: run.state,
        revision: run.revision,
        last_checkpoint: run.last_checkpoint.clone(),
        completion_seal: run.completion_seal.clone(),
    }
}

/// The control binding session bind would accept for this session now, or
/// `None`. The owned claim only proposes it; bind's own validation, run on
/// the same connection, decides. Bind also refuses a closed ancestor, a run
/// outside the active root execution, a pending handoff offer, and a binding
/// no canonical event recorded. Showing only what bind accepts means a host
/// never resends a binding bind refuses.
///
/// # Errors
///
/// Returns [`StoreError`] when the stored state cannot be read or is invalid.
pub(super) fn bindable_control_work_binding(
    store: &SqliteStore,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    work: &WorkItem,
    run: &WorkRun,
    claim: Option<&WorkClaim>,
    now: DateTime<Utc>,
) -> Result<Option<ControlWorkBinding>, StoreError> {
    bindable_control_work_binding_in_scope(
        store, project_id, session_id, work, run, claim, now, None,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "exact binding inputs and its optional read scope stay explicit"
)]
pub(super) fn bindable_control_work_binding_in_scope(
    store: &SqliteStore,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    work: &WorkItem,
    run: &WorkRun,
    claim: Option<&WorkClaim>,
    now: DateTime<Utc>,
    scope: Option<&crate::storage::RootReadScope<'_>>,
) -> Result<Option<ControlWorkBinding>, StoreError> {
    let Some(candidate) =
        crate::storage::owned_control_work_binding(work, run, claim, session_id, now)
    else {
        return Ok(None);
    };
    let bindable = match scope {
        Some(scope) => store.control_work_binding_bindable_in_scope(
            project_id, session_id, &candidate, now, scope,
        )?,
        None => store.control_work_binding_bindable(project_id, session_id, &candidate, now)?,
    };
    Ok(bindable.then_some(candidate))
}

pub(super) fn work_handoff_summary(offer: &WorkHandoffOffer) -> WorkHandoffSummary {
    WorkHandoffSummary {
        offer_id: offer.offer_id,
        from: offer.from.clone(),
        to: offer.to.clone(),
        state: offer.state,
        expires_at: offer.expires_at,
    }
}

pub(super) fn required_child_waiver_candidate(work: WorkItem) -> RequiredChildWaiverCandidate {
    RequiredChildWaiverCandidate {
        work_id: work.work_id,
        short_ref: work.short_ref,
        lifecycle: work.lifecycle,
    }
}

pub(super) fn work_memory_index(memory: MemorySummary) -> WorkMemoryIndexEntry {
    WorkMemoryIndexEntry {
        memory_id: memory.memory_id,
        version: memory.version,
        status: memory.status,
        kind: memory.kind,
        title: compact_text(&memory.title),
        sensitivity: memory.sensitivity,
        created_at: memory.created_at,
    }
}

pub(super) fn work_decomposition_summary(
    decomposition: &WorkDecomposition,
) -> WorkDecompositionSummary {
    let mut parent = work_item_summary(&decomposition.parent);
    minimize_work_item_summary(&mut parent);
    WorkDecompositionSummary {
        parent,
        child_count: decomposition.children.len(),
        children: decomposition
            .children
            .iter()
            .map(|child| WorkDecompositionChildSummary {
                work_id: child.work_id,
                short_ref: child.short_ref.clone(),
                revision: child.revision,
            })
            .collect(),
        details_omitted: true,
    }
}

fn minimize_work_item_summary(work: &mut WorkItemSummary) {
    work.title = compact_text_to(&work.title, 64);
    work.outcome.clear();
    work.acceptance.clear();
    work.labels.clear();
}

pub(super) fn compact_obligations(status: &ReadyWork) -> Vec<String> {
    status
        .why
        .iter()
        .take(MAX_FOCUS_RELATIONS)
        .map(|reason| compact_text(reason))
        .collect()
}

pub(super) fn compact_mutation_receipt(
    work: &WorkItem,
    control_binding: Option<ControlWorkBinding>,
    receipt: serde_json::Value,
) -> WorkMutationReceipt {
    if let Ok(existing) = serde_json::from_value::<WorkMutationReceipt>(receipt.clone()) {
        return existing;
    }
    let result = match receipt {
        serde_json::Value::Object(object) => {
            let allowed = [
                "applicability",
                "applicability_mismatch",
                "attached",
                "attribution_only",
                "blocker_id",
                "checkpoint",
                "claim_id",
                "completion_seal",
                "evidence",
                "evidence_kind",
                "expires_at",
                "fence",
                "generation",
                "lifecycle",
                "offer_id",
                "parent_ref",
                "position",
                "ready_count",
                "renewed",
                "required_child_waived",
                "revision",
                "run_id",
                "state",
                "superseded_by",
                "waiver_recorded",
                "work_revision",
            ];
            let work_id_text = work.work_id.0.to_string();
            let selected = object
                .into_iter()
                .filter(|(key, value)| {
                    // Preserve `work_id` only when the payload names a different
                    // work item than the outer receipt (such as a waived child).
                    let allowed_key = allowed.contains(&key.as_str())
                        || (key == "work_id"
                            && value.as_str().is_some_and(|id| id != work_id_text));
                    allowed_key
                        && (value.is_string()
                            || value.is_number()
                            || value.is_boolean()
                            || value.is_null()
                            || (key == "applicability"
                                && serde_json::from_value::<
                                    crate::domain::VerificationApplicability,
                                >(value.clone())
                                .is_ok()))
                })
                .map(|(key, value)| {
                    let value = value.as_str().map_or(value.clone(), |text| {
                        serde_json::Value::String(compact_text(text))
                    });
                    (key, value)
                })
                .collect();
            serde_json::Value::Object(selected)
        }
        serde_json::Value::String(value) => serde_json::Value::String(compact_text(&value)),
        scalar @ (serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)) => scalar,
        serde_json::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .filter(|value| value.is_string() || value.is_number() || value.is_boolean())
                .take(MAX_FOCUS_RELATIONS)
                .map(|value| {
                    value.as_str().map_or(value.clone(), |text| {
                        serde_json::Value::String(compact_text(text))
                    })
                })
                .collect(),
        ),
    };
    WorkMutationReceipt {
        work_id: work.work_id,
        work_ref: work.short_ref.clone(),
        revision: work.revision,
        control_binding,
        result,
    }
}

pub(super) fn bounded_ready_prefix(
    source: Vec<ReadyWorkSummary>,
    budget: usize,
) -> Result<Vec<ReadyWorkSummary>, StoreError> {
    let mut bounded = Vec::new();
    for mut item in source {
        bounded.push(item.clone());
        if serde_json::to_vec(&bounded)?.len() <= budget {
            continue;
        }
        bounded.pop();
        if bounded.is_empty() {
            minimize_work_item_summary(&mut item.work);
            item.why.clear();
            item.blocked_by.clear();
            item.reason_codes.truncate(MAX_FOCUS_RELATIONS);
            bounded.push(item);
            if serde_json::to_vec(&bounded)?.len() > budget {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "minimal work summary exceeds its {budget}-byte section budget"
                )));
            }
        }
        break;
    }
    Ok(bounded)
}

pub(super) fn count_omission(
    section: WorkNextSection,
    omitted_count: usize,
) -> WorkSectionOmission {
    WorkSectionOmission {
        section,
        reason: WorkSectionOmissionReason::CountLimit,
        omitted_count,
    }
}

/// The focus evidence to show: verifications first, newest first by run-feed
/// position, each preceded by the environment evidence it links to however
/// old that is, then everything else, newest first. A verification whose
/// environment no longer fits is left out whole: its environment is not shown
/// alone either, and the rows the pair would have displaced keep the slots.
pub(super) fn prioritized_focus_evidence(
    mut candidates: Vec<WorkEvidenceProjectionSummary>,
) -> Vec<ObjectId> {
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.run_position));
    let environment_hashes = candidates
        .iter()
        .filter(|candidate| candidate.kind == WorkEvidenceKind::Environment)
        .map(|candidate| candidate.hash.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut selected = Vec::new();
    // Environments of verifications left out for want of room.
    let mut withheld = std::collections::HashSet::new();
    for candidate in candidates
        .iter()
        .filter(|candidate| candidate.kind == WorkEvidenceKind::Verification)
    {
        match candidate.environment.as_ref() {
            Some(environment) if environment_hashes.contains(environment) => {
                let environment_is_visible = selected.contains(environment);
                let needed = usize::from(!environment_is_visible) + 1;
                if selected.len() + needed > MAX_FOCUS_RELATIONS {
                    withheld.insert(environment.clone());
                    continue;
                }
                // Environment first means byte trimming pops its dependent
                // verification before it can break visible typed closure.
                push_focus_evidence(&mut selected, environment);
                push_focus_evidence(&mut selected, &candidate.hash);
            }
            _ => push_focus_evidence(&mut selected, &candidate.hash),
        }
        if selected.len() == MAX_FOCUS_RELATIONS {
            return selected;
        }
    }
    for candidate in candidates {
        if candidate.kind != WorkEvidenceKind::Verification && !withheld.contains(&candidate.hash) {
            push_focus_evidence(&mut selected, &candidate.hash);
        }
        if selected.len() == MAX_FOCUS_RELATIONS {
            break;
        }
    }
    selected
}

fn push_focus_evidence(selected: &mut Vec<ObjectId>, evidence_id: &ObjectId) {
    if selected.len() < MAX_FOCUS_RELATIONS && !selected.contains(evidence_id) {
        selected.push(evidence_id.clone());
    }
}

pub(super) fn compact_work_evidence(evidence: &WorkEvidence) -> Result<String, StoreError> {
    let Some(gate) = evidence.gate.as_ref() else {
        return Ok(compact_text(&evidence.summary));
    };
    validate_gate_evidence_payload(evidence).map_err(StoreError::InvalidWorkProjection)?;
    Ok(gate_evidence_summary(gate, true))
}

pub(super) fn compact_restored_work_evidence(
    evidence: &RestoredWorkEvidence,
) -> Result<String, StoreError> {
    let Some(gate) = evidence.gate.as_ref() else {
        return Ok(compact_text(&evidence.summary));
    };
    gate.validate(&evidence.refs)
        .map_err(StoreError::InvalidWorkProjection)?;
    Ok(gate_evidence_summary(gate, true))
}

pub(super) fn project_full_note(
    note: &mut crate::storage::WorkNoteRecord,
) -> Result<(), StoreError> {
    if let Some(gate) = &note.gate {
        gate.validate(&note.refs)
            .map_err(StoreError::InvalidWorkProjection)?;
        note.summary = gate_evidence_summary(gate, false);
    } else if note.kind == WorkEvidenceKind::Environment {
        note.summary = "host-recorded environment identity".into();
    }
    Ok(())
}

fn gate_evidence_summary(gate: &crate::GateEvidenceRecord, compact: bool) -> String {
    let project = |text: &str| {
        if compact {
            compact_text(text)
        } else {
            text.to_owned()
        }
    };
    if gate.passed {
        return project(&format!("gate {} passed", gate.name));
    }
    let count = gate.failed.len();
    let limit = if compact { 2 } else { count };
    let listed = gate
        .failed
        .iter()
        .take(limit)
        .map(|failure| project(failure))
        .collect::<Vec<_>>()
        .join(", ");
    let omitted = count.saturating_sub(limit);
    let suffix = if omitted == 0 {
        String::new()
    } else {
        format!(" (+{omitted} more)")
    };
    project(&format!(
        "gate {} failed ({count} failures): {listed}{suffix}",
        gate.name
    ))
}

pub(super) fn work_evidence_summary(
    store: &SqliteStore,
    run_id: WorkRunId,
    evidence_id: &ObjectId,
) -> Result<WorkEvidenceSummary, StoreError> {
    match store.work_evidence_kind(run_id, evidence_id)? {
        WorkEvidenceKind::Generic => {
            let evidence = store.get::<WorkEvidence>(evidence_id)?.ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!(
                    "generic evidence object {evidence_id} is missing"
                ))
            })?;
            let summary = compact_work_evidence(&evidence)?;
            let gate = evidence.gate.as_ref().map(|gate| WorkGateEvidenceSummary {
                name: gate.name.clone(),
                passed: gate.passed,
                failed_count: gate.failed.len(),
            });
            Ok(WorkEvidenceSummary {
                applicability: None,
                display_actor_id: Some(evidence.actor.actor_id.clone()),
                display_actor_session_id: evidence.actor.session_id.clone(),
                display_actor_kind: Some(evidence.actor.actor_kind.clone()),
                root_position: None,
                evidence: evidence_id.clone(),
                evidence_kind: WorkEvidenceKind::Generic,
                non_holder: false,
                gate,
                workspace_id: None,
                source_revision: None,
                producer_session_id: evidence.actor.session_id.clone(),
                actor_id: Some(compact_text(&evidence.actor.actor_id)),
                actor_context: projected_actor_context(&evidence.actor),
                check_kind: None,
                check_fingerprint: None,
                verification_result: None,
                environment_fingerprint: None,
                environment: None,
                environment_components: None,
                summary,
                created_at: evidence.created_at,
            })
        }
        WorkEvidenceKind::Verification => {
            let evidence = store.load_verification_evidence(evidence_id)?;
            Ok(WorkEvidenceSummary {
                applicability: evidence.applicability,
                display_actor_id: Some(evidence.actor.actor_id.clone()),
                display_actor_session_id: evidence.actor.session_id.clone(),
                display_actor_kind: Some(evidence.actor.actor_kind.clone()),
                root_position: None,
                evidence: evidence_id.clone(),
                evidence_kind: WorkEvidenceKind::Verification,
                non_holder: false,
                gate: None,
                workspace_id: Some(compact_text(&evidence.source_basis.workspace_id)),
                source_revision: evidence.source_basis.legacy_revision().map(compact_text),
                producer_session_id: Some(evidence.session_id),
                actor_id: Some(compact_text(&evidence.actor.actor_id)),
                actor_context: projected_actor_context(&evidence.actor),
                check_kind: Some(evidence.check_kind),
                check_fingerprint: Some(evidence.check_fingerprint),
                verification_result: Some(evidence.result),
                environment_fingerprint: None,
                environment: evidence.environment,
                environment_components: None,
                summary: compact_text(&evidence.summary),
                created_at: evidence.completed_at,
            })
        }
        WorkEvidenceKind::Imported => {
            let record = store.imported_consumption_record(evidence_id)?;
            Ok(WorkEvidenceSummary {
                applicability: None,
                display_actor_id: Some(record.actor.actor_id.clone()),
                display_actor_session_id: record.actor.session_id.clone(),
                display_actor_kind: Some(record.actor.actor_kind.clone()),
                root_position: None,
                evidence: evidence_id.clone(),
                evidence_kind: WorkEvidenceKind::Imported,
                non_holder: false,
                gate: None,
                workspace_id: None,
                source_revision: None,
                producer_session_id: None,
                actor_id: Some(compact_text(&record.actor.actor_id)),
                actor_context: projected_actor_context(&record.actor),
                check_kind: None,
                check_fingerprint: None,
                verification_result: None,
                environment_fingerprint: None,
                environment: None,
                environment_components: None,
                summary: format!(
                    "explicit imported proof use; decision {}",
                    record.request.decision
                ),
                created_at: record.recorded_at,
            })
        }
        WorkEvidenceKind::Environment => {
            let evidence = store.load_environment_evidence(evidence_id)?;
            Ok(WorkEvidenceSummary {
                applicability: None,
                display_actor_id: Some(evidence.actor.actor_id.clone()),
                display_actor_session_id: evidence.actor.session_id.clone(),
                display_actor_kind: Some(evidence.actor.actor_kind.clone()),
                root_position: None,
                evidence: evidence_id.clone(),
                evidence_kind: WorkEvidenceKind::Environment,
                non_holder: false,
                gate: None,
                workspace_id: Some(compact_text(&evidence.source_basis.workspace_id)),
                source_revision: Some(compact_text(&evidence.source_basis.source_revision)),
                producer_session_id: Some(evidence.session_id),
                actor_id: Some(compact_text(&evidence.actor.actor_id)),
                actor_context: projected_actor_context(&evidence.actor),
                check_kind: None,
                check_fingerprint: None,
                verification_result: None,
                environment_fingerprint: Some(evidence.environment_fingerprint),
                environment: None,
                environment_components: evidence.components,
                summary: "host-recorded environment identity".into(),
                created_at: evidence.observed_at,
            })
        }
    }
}

pub(super) fn restored_work_evidence_summary(
    evidence_id: ObjectId,
    evidence: &RestoredWorkEvidence,
) -> Result<WorkEvidenceSummary, StoreError> {
    let summary = compact_restored_work_evidence(evidence)?;
    let gate = evidence.gate.as_ref().map(|gate| WorkGateEvidenceSummary {
        name: gate.name.clone(),
        passed: gate.passed,
        failed_count: gate.failed.len(),
    });
    Ok(WorkEvidenceSummary {
        applicability: None,
        display_actor_id: Some(evidence.actor.actor_id.clone()),
        display_actor_session_id: evidence.actor.session_id.clone(),
        display_actor_kind: Some(evidence.actor.actor_kind.clone()),
        root_position: None,
        evidence: evidence_id,
        non_holder: false,
        evidence_kind: WorkEvidenceKind::Generic,
        gate,
        workspace_id: None,
        source_revision: None,
        producer_session_id: evidence.actor.session_id.clone(),
        actor_id: Some(compact_text(&evidence.actor.actor_id)),
        actor_context: projected_actor_context(&evidence.actor),
        check_kind: None,
        check_fingerprint: None,
        verification_result: None,
        environment_fingerprint: None,
        environment: None,
        environment_components: None,
        summary,
        created_at: evidence.created_at,
    })
}

pub(super) fn work_observation_summary(
    observation_id: ObjectId,
    observation: &crate::domain::WorkObservation,
) -> WorkEvidenceSummary {
    WorkEvidenceSummary {
        applicability: None,
        display_actor_id: Some(observation.actor.actor_id.clone()),
        display_actor_session_id: observation.actor.session_id.clone(),
        display_actor_kind: Some(observation.actor.actor_kind.clone()),
        root_position: None,
        evidence: observation_id,
        non_holder: true,
        evidence_kind: WorkEvidenceKind::Generic,
        gate: None,
        workspace_id: None,
        source_revision: None,
        producer_session_id: observation.actor.session_id.clone(),
        actor_id: Some(compact_text(&observation.actor.actor_id)),
        actor_context: projected_actor_context(&observation.actor),
        check_kind: None,
        check_fingerprint: None,
        verification_result: None,
        environment_fingerprint: None,
        environment: None,
        environment_components: None,
        summary: compact_text(&observation.summary),
        created_at: observation.created_at,
    }
}

fn work_obligation_summary(record: &crate::storage::WorkObligationRecord) -> WorkObligationSummary {
    let evidence = record.resolution.as_ref().and_then(|event| {
        if let WorkObligationResolution::Satisfied { evidence, .. } = &event.resolution {
            Some(evidence.clone())
        } else {
            None
        }
    });
    let waived_by = record.resolution.as_ref().and_then(|event| {
        if let WorkObligationResolution::Waived { waived_by, .. } = &event.resolution {
            Some(compact_text(waived_by))
        } else {
            None
        }
    });
    let guidance = if record.state == WorkObligationState::Open {
        WorkObligationGuidance::RecordVerificationThenCheckpoint {
            requirement: record.obligation.requirement.clone(),
        }
    } else {
        WorkObligationGuidance::None
    };
    WorkObligationSummary {
        obligation_id: record.obligation.obligation_id,
        definition: record.definition_id.clone(),
        rule_set: record.obligation.rule_set.clone(),
        state: record.state,
        rule: record.obligation.rule.clone(),
        requirement: record.obligation.requirement.clone(),
        triggering_observation: record.obligation.triggering_observation.clone(),
        resolution: record.resolution_id.clone(),
        evidence,
        waived_by,
        untested_change: None,
        displaced_change: None,
        reported_source_change: None,
        guidance,
        completion_action: None,
    }
}

/// Whether a run's obligations are history: the run completed or a
/// completion seal binds it. Every reader decides it here.
pub(super) fn obligations_are_historical(run: &crate::domain::WorkRun) -> bool {
    run.is_finished()
}

/// Marks `page` as history: it owes nothing, so it counts no open or
/// action-required obligation, classifies none for completion, and gives
/// every item `none` guidance, while its rows stay as stored.
fn mark_historical(page: &mut WorkObligationPage) {
    page.historical = true;
    page.open_total = Some(0);
    page.action_required_total = Some(0);
    for item in &mut page.items {
        item.guidance = WorkObligationGuidance::None;
        item.completion_action = None;
    }
}

/// A stored receipt's obligation page as a replay shows it now. The receipt
/// is returned as recorded, but once the run its obligations belong to has
/// completed or been sealed, its page owes nothing and reads as history.
/// That run is read from the page's own rows, through their immutable
/// obligation definitions, never inferred from the item, whose newest run
/// may be a later one. A page with no rows can still offer owed work: when
/// its count is positive, or when it has no count, as a page stored before
/// counts existed may not, and left rows out. Then the run the receipt names
/// (`run_hint`) decides; otherwise the page is returned as recorded. The
/// stored receipt is never rewritten.
pub(super) fn replayed_obligation_page(
    store: &SqliteStore,
    run_hint: Option<WorkRunId>,
    page: &mut WorkObligationPage,
) -> Result<(), StoreError> {
    let run_id = match page.items.first() {
        Some(item) => {
            let definition: crate::domain::WorkObligation =
                store.get(&item.definition)?.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(format!(
                        "obligation {} has no canonical definition",
                        item.obligation_id.0
                    ))
                })?;
            Some(definition.run_id)
        }
        None if page
            .open_total
            .map_or(page.omitted_count > 0, |open| open > 0) =>
        {
            run_hint
        }
        None => None,
    };
    let Some(run_id) = run_id else {
        return Ok(());
    };
    if obligations_are_historical(&store.get_work_run(run_id)?) {
        mark_historical(page);
    }
    Ok(())
}

pub(super) fn work_obligation_page(
    store: &SqliteStore,
    work_id: WorkId,
) -> Result<WorkObligationPage, StoreError> {
    let Some(run) = store.latest_work_run(work_id)? else {
        // No run, no obligation: the count is known to be zero, so an absent
        // count only ever marks a page stored before the count existed.
        return Ok(WorkObligationPage {
            open_total: Some(0),
            ..WorkObligationPage::default()
        });
    };
    disclosed_work_obligation_page(
        store,
        &store.work_run_obligations(run.run_id)?,
        obligations_are_historical(&run),
    )
}

/// The obligations a refused completion answers with, read from the state
/// before completion's own waivers, disclosed like any other page.
pub(super) fn work_completion_recovery_page(
    store: &SqliteStore,
    snapshot: &CompletionRecoverySnapshot,
) -> Result<WorkObligationPage, StoreError> {
    let state = matches!(
        &snapshot.recovery.cause,
        WorkCompletionRecoveryCause::OpenObligation { .. }
    )
    .then_some(WorkObligationState::Open);
    let records: Vec<_> = snapshot
        .obligations
        .iter()
        .filter(|record| state.is_none_or(|expected| record.state == expected))
        .cloned()
        .collect();
    // A refused completion's run is live, so its obligations are owed.
    disclosed_work_obligation_page(store, &records, false)
}

/// The obligations a completion seal froze, read back at the seal's cut:
/// the rows it binds must match its bindings exactly, and any other row on
/// the run must have been opened after the cut, by an observation recorded
/// once the run had finished. Those later rows are history the seal never
/// saw, so they neither break the readback nor join the sealed page.
pub(super) fn sealed_work_obligation_page(
    store: &SqliteStore,
    seal: &CompletionSeal,
) -> Result<WorkObligationPage, StoreError> {
    let (records, later): (Vec<_>, Vec<_>) = store
        .work_run_obligations(seal.run_id)?
        .into_iter()
        .partition(|record| {
            seal.obligations.iter().any(|binding| {
                binding.obligation_id == record.obligation.obligation_id
                    && binding.definition == record.definition_id
            })
        });
    if let Some(record) = later.iter().find(|record| {
        record.obligation.trigger_position.feed != crate::domain::FeedId::RunExecution(seal.run_id)
            || record.obligation.trigger_position.position <= seal.completion_cut.position
    }) {
        return Err(StoreError::InvalidWorkProjection(format!(
            "obligation {} on sealed run {:?} is neither bound by its seal nor opened after its cut",
            record.obligation.obligation_id.0, seal.run_id
        )));
    }
    let mut bindings = records
        .iter()
        .map(|record| {
            let resolution = record.resolution_id.clone().ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!(
                    "sealed obligation {} has no terminal resolution",
                    record.obligation.obligation_id.0
                ))
            })?;
            Ok(crate::CompletionObligationBinding {
                obligation_id: record.obligation.obligation_id,
                definition: record.definition_id.clone(),
                resolution,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    bindings.sort_by(|left, right| {
        left.obligation_id
            .0
            .as_bytes()
            .cmp(right.obligation_id.0.as_bytes())
            .then_with(|| left.definition.as_str().cmp(right.definition.as_str()))
    });
    if bindings != seal.obligations {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {:?} does not match its canonical obligation closure",
            seal.run_id
        )));
    }
    disclosed_work_obligation_page(store, &records, true)
}

/// The bounded page of `records` alone, for tests of the bounds.
#[cfg(test)]
pub(super) fn work_obligation_page_from_records(
    records: Vec<crate::storage::WorkObligationRecord>,
) -> Result<WorkObligationPage, StoreError> {
    let mut page = count_bounded_work_obligation_page(records);
    while serde_json::to_vec(&page)?.len() > MAX_OBLIGATION_PAGE_BYTES
        && trim_obligation_page_once(&mut page)
    {}
    Ok(page)
}

/// Whether an obligation stands for a source change no matching passing test
/// followed: a waived obligation of the stock source-change rule.
fn records_untested_change(
    state: WorkObligationState,
    rule: &crate::BuiltinObligationRuleRef,
    requirement: &crate::VerificationRequirement,
) -> bool {
    state == WorkObligationState::Waived
        && crate::control::is_stock_source_change_obligation(rule, requirement)
}

/// Whether an obligation stands for a source change a named root displaced:
/// a displaced obligation of a source-change rule, stock or operator-selected.
fn records_displaced_change(
    state: WorkObligationState,
    rule: &crate::BuiltinObligationRuleRef,
) -> bool {
    state == WorkObligationState::Displaced && crate::control::is_source_change_obligation(rule)
}

/// The bounded page of `records` that also says, on every obligation of the
/// stock source-change rule, how the host reported the change that opened
/// it; names, on each waived one, the change no matching passing test
/// followed, and on each displaced one of any source-change rule the change a
/// named root displaced; and counts every such change on the run. It loads
/// the triggering observation of each such obligation, so a missing one fails
/// the page whatever the obligation's state.
///
/// A `historical` page belongs to a run that completed or that a seal binds:
/// its rows are read as stored, but none is owed, so it counts no open or
/// action-required obligation, classifies none for completion, and gives
/// every item `none` guidance.
pub(super) fn disclosed_work_obligation_page(
    store: &SqliteStore,
    records: &[crate::storage::WorkObligationRecord],
    historical: bool,
) -> Result<WorkObligationPage, StoreError> {
    let untested_total = records
        .iter()
        .filter(|record| {
            records_untested_change(
                record.state,
                &record.obligation.rule,
                &record.obligation.requirement,
            )
        })
        .count();
    // Several rules may open obligations for one change: count the change once.
    let displaced_total = records
        .iter()
        .filter(|record| records_displaced_change(record.state, &record.obligation.rule))
        .map(|record| &record.obligation.triggering_observation)
        .collect::<std::collections::HashSet<_>>()
        .len();
    let mut page = count_bounded_work_obligation_page(records.to_vec());
    page.untested_total = untested_total;
    page.displaced_total = displaced_total;
    let open_records = records
        .iter()
        .filter(|record| !historical && record.state == WorkObligationState::Open)
        .collect::<Vec<_>>();
    let actions = if open_records.is_empty() {
        page.action_required_total = Some(0);
        Vec::new()
    } else if store.acceptance_evaluation_policy()?.is_evaluated() {
        let obligations = open_records
            .iter()
            .map(|record| &record.obligation)
            .collect::<Vec<_>>();
        let actions = store.work_obligation_completion_actions(&obligations)?;
        page.action_required_total = Some(
            actions
                .iter()
                .filter(|action| {
                    !matches!(
                        action,
                        crate::storage::WorkObligationCompletionAction::DoneWaives
                            | crate::storage::WorkObligationCompletionAction::DoneDisplaces
                    )
                })
                .count(),
        );
        actions
    } else {
        Vec::new()
    };
    let open_record_of = |item: &WorkObligationSummary| {
        open_records
            .iter()
            .position(|record| record.obligation.obligation_id == item.obligation_id)
            .ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "bounded obligation is absent from its source records".into(),
                )
            })
    };
    // Under a self-asserted policy the page's reminders still say what `done`
    // would do, so the obligations this bounded page shows are classified,
    // and only those: the read cost stays bounded by the page. The count of
    // obligations needing action stays an evaluated-policy disclosure.
    let visible_actions = if page.action_required_total.is_none() {
        let visible = page
            .items
            .iter()
            .filter(|item| !historical && item.state == WorkObligationState::Open)
            .map(|item| open_record_of(item).map(|index| &open_records[index].obligation))
            .collect::<Result<Vec<_>, StoreError>>()?;
        if visible.is_empty() {
            Vec::new()
        } else {
            let actions = store.work_obligation_completion_actions(&visible)?;
            visible
                .iter()
                .map(|obligation| obligation.obligation_id)
                .zip(actions)
                .collect()
        }
    } else {
        Vec::new()
    };
    if historical {
        mark_historical(&mut page);
    }
    for item in &mut page.items {
        if !historical && item.state == WorkObligationState::Open {
            if page.action_required_total.is_some() {
                item.completion_action = Some(actions[open_record_of(item)?]);
            } else {
                item.completion_action = visible_actions
                    .iter()
                    .find(|(id, _)| *id == item.obligation_id)
                    .map(|(_, action)| *action);
            }
        }
        let stock =
            crate::control::is_stock_source_change_obligation(&item.rule, &item.requirement);
        let displaced = records_displaced_change(item.state, &item.rule);
        if !stock && !displaced {
            continue;
        }
        let change = store.source_observation(&item.triggering_observation)?;
        if stock {
            item.reported_source_change = change.reported_source_change;
        }
        if displaced {
            let basis = change.source_basis.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!(
                    "displaced obligation {} has no recorded workspace",
                    item.obligation_id.0
                ))
            })?;
            item.displaced_change = Some(super::DisplacedSourceChange {
                observation_id: compact_text(&change.label),
                workspace_id: compact_text(&basis.workspace_id),
                source_revision: basis.legacy_revision().map(compact_text),
                source_id_summary: basis.source_id().map(crate::source::SourceId::summary),
            });
            continue;
        }
        if !records_untested_change(item.state, &item.rule, &item.requirement) {
            continue;
        }
        item.untested_change = Some(super::UntestedSourceChange {
            observation_id: compact_text(&change.label),
            source_id_summary: change
                .source_basis
                .as_ref()
                .and_then(|basis| basis.source_id())
                .map(crate::source::SourceId::summary),
            source_revision: change
                .source_basis
                .and_then(|basis| basis.legacy_revision().map(compact_text)),
            observed_at: change.observed_at,
            reported_source_change: change.reported_source_change,
        });
    }
    while serde_json::to_vec(&page)?.len() > MAX_OBLIGATION_PAGE_BYTES
        && trim_obligation_page_once(&mut page)
    {}
    Ok(page)
}

pub(super) fn count_bounded_work_obligation_page(
    mut records: Vec<crate::storage::WorkObligationRecord>,
) -> WorkObligationPage {
    records.sort_by(|left, right| {
        match (
            left.state == WorkObligationState::Open,
            right.state == WorkObligationState::Open,
        ) {
            (true, true) => left
                .obligation
                .trigger_position
                .position
                .cmp(&right.obligation.trigger_position.position)
                .then_with(|| {
                    left.obligation
                        .obligation_id
                        .0
                        .as_bytes()
                        .cmp(right.obligation.obligation_id.0.as_bytes())
                }),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => right
                .resolution_position
                .as_ref()
                .map(|position| position.position)
                .cmp(
                    &left
                        .resolution_position
                        .as_ref()
                        .map(|position| position.position),
                )
                .then_with(|| {
                    left.obligation
                        .obligation_id
                        .0
                        .as_bytes()
                        .cmp(right.obligation.obligation_id.0.as_bytes())
                }),
        }
    });
    let open_total = records
        .iter()
        .filter(|record| record.state == WorkObligationState::Open)
        .count();
    let omitted_count = records.len().saturating_sub(MAX_FOCUS_RELATIONS);
    if omitted_count > 0 {
        records.truncate(MAX_FOCUS_RELATIONS);
    }
    WorkObligationPage {
        items: records.iter().map(work_obligation_summary).collect(),
        omitted_count,
        untested_total: 0,
        displaced_total: 0,
        open_total: Some(open_total),
        historical: false,
        action_required_total: None,
    }
}

fn trim_obligation_page_once(page: &mut WorkObligationPage) -> bool {
    if page.items.is_empty() {
        return false;
    }
    page.items.pop();
    page.omitted_count = page.omitted_count.saturating_add(1);
    true
}

fn record_byte_omission(response: &mut WorkNextView, section: WorkNextSection) {
    if let Some(existing) = response.omissions.iter_mut().find(|entry| {
        entry.section == section && entry.reason == WorkSectionOmissionReason::ByteBudget
    }) {
        existing.omitted_count += 1;
    } else {
        response.omissions.push(WorkSectionOmission {
            section,
            reason: WorkSectionOmissionReason::ByteBudget,
            omitted_count: 1,
        });
    }
}

pub(super) fn fit_work_next_response(response: &mut WorkNextView) -> Result<(), StoreError> {
    while serde_json::to_vec(response)?.len() > MAX_AGENT_WORK_RESPONSE_BYTES {
        if response.discovery.shorten_status_previews() {
            continue;
        }
        if response.agent_lists.is_some() && shed_work_next_focus(response) {
            continue;
        }
        if response.discovery.shed_one() {
            continue;
        }
        if response.memories.take().is_some() {
            // The fixed-size signal is advisory and reannounces until it is
            // delivered. Recording a larger omission row here would increase
            // the response that this pass is trying to fit.
            continue;
        }
        if let Some(catalog) = response
            .catalog
            .as_mut()
            .filter(|catalog| catalog.items.len() > 1)
            && catalog.items.pop().is_some()
        {
            catalog.next_after = catalog.items.last().map(|item| item.work.work_id);
            record_byte_omission(response, WorkNextSection::Catalog);
            continue;
        }
        if response
            .ready
            .as_mut()
            .is_some_and(|ready| ready.len() > 1 && ready.pop().is_some())
        {
            record_byte_omission(response, WorkNextSection::Ready);
            continue;
        }
        if shed_work_next_focus(response) {
            continue;
        }
        break;
    }
    Ok(())
}

pub(super) fn fit_focus_response(response: &mut WorkFocusView) -> Result<(), StoreError> {
    fit_focus_response_reserving(response, 0)
}

/// Fits `response` so that it and `reserved` more bytes the caller writes
/// beside it stay within the agent response budget.
pub(super) fn fit_focus_response_reserving(
    response: &mut WorkFocusView,
    reserved: usize,
) -> Result<(), StoreError> {
    let limit = MAX_AGENT_WORK_RESPONSE_BYTES.saturating_sub(reserved);
    while serde_json::to_vec(response)?.len() > limit && trim_focus_once(response) {
        if let Some(existing) = response.omissions.iter_mut().find(|entry| {
            entry.section == WorkNextSection::Focus
                && entry.reason == WorkSectionOmissionReason::ByteBudget
        }) {
            existing.omitted_count += 1;
        } else {
            response.omissions.push(WorkSectionOmission {
                section: WorkNextSection::Focus,
                reason: WorkSectionOmissionReason::ByteBudget,
                omitted_count: 1,
            });
        }
    }
    Ok(())
}

/// The outer verbose renderer measures complete text and compact
/// application-receipt JSON; shed recoverable focus context before its
/// primary held/assigned duties.
pub(crate) fn shed_work_next_focus(response: &mut WorkNextView) -> bool {
    if response.focus.as_mut().is_some_and(trim_focus_once) {
        record_byte_omission(response, WorkNextSection::Focus);
        true
    } else {
        false
    }
}

fn trim_focus_once(focus: &mut WorkFocusView) -> bool {
    // History is held oldest first: shed the oldest event and keep the newest.
    if !focus.history.items.is_empty() {
        focus.history.items.remove(0);
        focus.history.omitted = focus.history.omitted.saturating_add(1);
        return true;
    }
    if !focus.restored_history.items.is_empty() {
        focus.restored_history.items.remove(0);
        focus.restored_history.omitted = focus.restored_history.omitted.saturating_add(1);
        return true;
    }
    if let Some(blocker) = focus
        .blockers
        .iter_mut()
        .rev()
        .find(|blocker| !blocker.detail.is_empty())
    {
        blocker.detail.clear();
        return true;
    }
    if focus.memories.pop().is_some() {
        return true;
    }
    if focus.children.pop().is_some() {
        return true;
    }
    focus.prerequisites.pop().is_some()
        || focus.handoffs.pop().is_some()
        || trim_obligation_page_once(&mut focus.obligation_page)
        || trim_focus_evidence_once(focus)
}

fn trim_focus_evidence_once(focus: &mut WorkFocusView) -> bool {
    if focus.evidence_items.pop().is_some() {
        focus.evidence.pop();
        true
    } else {
        focus.evidence.pop().is_some()
    }
}

pub(super) fn ensure_agent_response_budget<T: Serialize>(
    response: &T,
    operation: &str,
) -> Result<(), StoreError> {
    let size = serde_json::to_vec(response)?.len();
    if size > MAX_AGENT_WORK_RESPONSE_BYTES {
        return Err(StoreError::InvalidWorkProjection(format!(
            "{operation} response is {size} bytes, exceeding the {MAX_AGENT_WORK_RESPONSE_BYTES}-byte agent protocol limit"
        )));
    }
    Ok(())
}

//! Linear-time per-run audit for `unadmitted_execution_observation` records.
//!
//! `unadmitted_observation_is_consistent_on` reconstructs historical claim
//! epochs, named-root lifecycles, and source-change accounting by querying
//! earlier positions on the run feed for each observation. On long-lived runs
//! with thousands of unadmitted observations that becomes O(M^2) per run and
//! multiplies by 3 when `verify_work_feed_integrity` revisits every feed copy.
//! This module walks each run's `run_execution` feed once in ascending position
//! order and computes the exact same consistency predicate in O(M log K) (with
//! O(1) per-workspace repeat-movement tracking), falling back to the per-record
//! SQL checker whenever a row is non-canonical, corrupt, imported, or duplicated.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use super::super::completion::finished_run_cut_on;
use super::super::query::parse_work_run_id;
use super::super::{current_run_feed_cut_on, load_work_item, load_work_run};
use super::{policy_basis_is_coherent_on, records_claim_epoch};
use crate::ObjectId;
use crate::canonical::CanonicalObject;
use crate::domain::{
    ControlWorkBinding, EnvironmentEvidence, ExecutionObservation, NamedRootBindingEvent,
    NamedRootBindingKind, NamedRootState, ObservationAccounting, ObservationAdmission,
    ObservationAuditReason, ObservationPolicyBasis, ObservationRootBasis, ObservedSourceChange,
    ProjectId, ProjectPolicyEpoch, RecordedOccurrence, RootExecutionId, SourceObservation,
    SourceRootState, UnadmittedExecutionObservation, VerificationSourceBasis,
    VerificationSourceIdentity, WorkClaimId, WorkClaimState, WorkEvent, WorkId, WorkLifecycle,
    WorkRunState, WorkTransition,
};
use crate::storage::StoreError;

struct RunAuditMeta {
    item_project_id: ProjectId,
    run_work_id: WorkId,
    run_root_execution_id: RootExecutionId,
    head_position: i64,
    finished_cut: Option<i64>,
}

/// Tracks the two most recent distinct keys observed in strictly increasing
/// position order. Because positions arrive monotonically, the newest position
/// for any key other than `target` is either `top1.1` (when `top1.0 != target`)
/// or `top2.1` (when `top1.0 == target`), giving O(1) insert, query, and space.
#[derive(Default)]
struct TopTwo {
    top1: Option<(String, i64)>,
    top2: Option<(String, i64)>,
}

impl TopTwo {
    fn record(&mut self, key: String, position: i64) {
        if let Some((top_key, top_pos)) = &mut self.top1
            && top_key == &key
        {
            *top_pos = position;
            return;
        }
        self.top2 = self.top1.take();
        self.top1 = Some((key, position));
    }

    fn max_pos(&self) -> Option<i64> {
        self.top1.as_ref().map(|(_, pos)| *pos)
    }

    fn max_pos_other_than(&self, target: &str) -> Option<i64> {
        match &self.top1 {
            Some((top_key, _)) if top_key == target => self.top2.as_ref().map(|(_, pos)| *pos),
            Some((_, pos)) => Some(*pos),
            None => None,
        }
    }
}

/// Per-workspace O(1) source-identity movement tracker partitioned by the three
/// `VerificationSourceIdentity::compare_source` compatibility classes:
/// - `legacy`: `VerificationSourceIdentity::Legacy` (compared by `source_revision`)
/// - `source_with_delta`: `SourceId` with `git_delta.is_some()`
/// - `source_without_delta`: `SourceId` with `git_delta.is_none()`
///
/// Cross-class rules match `VerificationSourceIdentity::compare_source`:
/// - `Legacy` vs either `SourceId` shape is `Some(false)` (counts as moved).
/// - `SourceId` with `git_delta` vs without `git_delta` is `None` (mixed shape,
///   does not count as `Some(false)`).
#[derive(Default)]
struct WorkspaceTopTwo {
    legacy: TopTwo,
    source_with_delta: TopTwo,
    source_without_delta: TopTwo,
}

impl WorkspaceTopTwo {
    fn record(&mut self, identity: &VerificationSourceIdentity, position: i64) -> bool {
        match identity {
            VerificationSourceIdentity::Legacy {
                source_revision, ..
            } => {
                self.legacy.record(source_revision.clone(), position);
                true
            }
            VerificationSourceIdentity::SourceId { source_id } => {
                let Ok(canonical) = serde_json_canonicalizer::to_string(source_id) else {
                    return false;
                };
                if source_id.git_delta.is_some() {
                    self.source_with_delta.record(canonical, position);
                } else {
                    self.source_without_delta.record(canonical, position);
                }
                true
            }
        }
    }

    fn moved_since(&self, change_position: i64, target: &VerificationSourceIdentity) -> bool {
        match target {
            VerificationSourceIdentity::Legacy {
                source_revision, ..
            } => {
                self.legacy
                    .max_pos_other_than(source_revision)
                    .is_some_and(|p| p > change_position)
                    || self
                        .source_with_delta
                        .max_pos()
                        .is_some_and(|p| p > change_position)
                    || self
                        .source_without_delta
                        .max_pos()
                        .is_some_and(|p| p > change_position)
            }
            VerificationSourceIdentity::SourceId { source_id } => {
                let Ok(canonical) = serde_json_canonicalizer::to_string(source_id) else {
                    return false;
                };
                let same_shape_moved = if source_id.git_delta.is_some() {
                    self.source_with_delta
                        .max_pos_other_than(&canonical)
                        .is_some_and(|p| p > change_position)
                } else {
                    self.source_without_delta
                        .max_pos_other_than(&canonical)
                        .is_some_and(|p| p > change_position)
                };
                same_shape_moved || self.legacy.max_pos().is_some_and(|p| p > change_position)
            }
        }
    }
}

/// Forward-maintained source history for one `run_execution` feed.
#[derive(Default)]
struct RunSourceState {
    latest_mutation_in_workspace: HashMap<String, (i64, SourceObservation)>,
    latest_named_root_mutation: HashMap<(String, i64), (i64, SourceObservation)>,
    latest_unlocated_mutation_pos: Option<i64>,
    seen_in_workspace: HashMap<String, WorkspaceTopTwo>,
}

impl RunSourceState {
    fn record_seen_basis(&mut self, position: i64, basis: &VerificationSourceBasis) -> bool {
        self.seen_in_workspace
            .entry(basis.workspace_id.clone())
            .or_default()
            .record(&basis.identity, position)
    }

    fn record_source_observation(&mut self, position: i64, observation: SourceObservation) -> bool {
        if let Some(basis) = observation.source_basis.as_ref()
            && !self.record_seen_basis(position, basis)
        {
            return false;
        }
        if !observation.source_changed {
            return true;
        }
        match observation.source_basis.as_ref() {
            None => {
                self.latest_unlocated_mutation_pos = Some(position);
            }
            Some(basis) => {
                let workspace = basis.workspace_id.clone();
                if basis.source_root_state == Some(SourceRootState::Named)
                    && let Some(generation) = basis.source_root_generation
                {
                    self.latest_named_root_mutation.insert(
                        (workspace.clone(), generation),
                        (position, observation.clone()),
                    );
                }
                self.latest_mutation_in_workspace
                    .insert(workspace, (position, observation));
            }
        }
        true
    }

    fn record_environment_evidence(
        &mut self,
        position: i64,
        evidence: &EnvironmentEvidence,
    ) -> bool {
        let basis: VerificationSourceBasis = evidence.source_basis.clone().into();
        self.record_seen_basis(position, &basis)
    }

    fn moved_since_in_workspace(
        &self,
        workspace: &str,
        change_position: i64,
        target: &VerificationSourceIdentity,
    ) -> bool {
        self.seen_in_workspace
            .get(workspace)
            .is_some_and(|tracker| tracker.moved_since(change_position, target))
    }
}

use crate::storage::doctor::json_wire;

fn claim_id_field_is_canonical(bytes: &[u8], path: &[&str], claim_id: WorkClaimId) -> bool {
    json_wire::raw_string_equals(bytes, path, &claim_id.0.to_string())
}

fn source_basis_fields_are_canonical(
    bytes: &[u8],
    basis_path: &[&str],
    basis: &VerificationSourceBasis,
) -> bool {
    let Ok(Some(basis_raw)) = json_wire::first_path_raw_slice(bytes, basis_path) else {
        return false;
    };
    if json_wire::has_ambiguous_json_escape_or_nul(basis_raw) {
        return false;
    }
    let child_path = |field: &'static str| -> Vec<&str> {
        let mut p = Vec::with_capacity(basis_path.len() + 1);
        p.extend_from_slice(basis_path);
        p.push(field);
        p
    };
    if !json_wire::raw_decoded_string_equals(
        bytes,
        &child_path("workspace_id"),
        &basis.workspace_id,
    ) {
        return false;
    }
    let state_ok = match basis.source_root_state {
        Some(SourceRootState::Named) => {
            json_wire::raw_string_equals(bytes, &child_path("source_root_state"), "named")
        }
        Some(SourceRootState::Ended) => {
            json_wire::raw_string_equals(bytes, &child_path("source_root_state"), "ended")
        }
        None => matches!(
            json_wire::first_path_raw_slice(bytes, &child_path("source_root_state")),
            Ok(None | Some(b"null"))
        ),
    };
    if !state_ok {
        return false;
    }
    let gen_ok = match basis.source_root_generation {
        Some(generation) => {
            json_wire::raw_i64_equals(bytes, &child_path("source_root_generation"), generation)
        }
        None => matches!(
            json_wire::first_path_raw_slice(bytes, &child_path("source_root_generation")),
            Ok(None | Some(b"null"))
        ),
    };
    if !gen_ok {
        return false;
    }
    match &basis.identity {
        VerificationSourceIdentity::Legacy {
            source_revision, ..
        } => {
            json_wire::raw_decoded_string_equals(
                bytes,
                &child_path("source_revision"),
                source_revision,
            ) && matches!(
                json_wire::first_path_raw_slice(bytes, &child_path("source_id")),
                Ok(None | Some(b"null"))
            )
        }
        VerificationSourceIdentity::SourceId { source_id } => {
            let Ok(canon) = serde_json_canonicalizer::to_vec(source_id) else {
                return false;
            };
            json_wire::raw_slice_equals(bytes, &child_path("source_id"), &canon)
                && matches!(
                    json_wire::first_path_raw_slice(bytes, &child_path("source_revision")),
                    Ok(None | Some(b"null"))
                )
        }
    }
}

fn accounting_kind_wire(accounting: &ObservationAccounting) -> &'static str {
    match accounting {
        ObservationAccounting::Sighting {} => "sighting",
        ObservationAccounting::SourceChange { .. } => "source_change",
        ObservationAccounting::Repeat { .. } => "repeat",
        ObservationAccounting::NoSourceChange {} => "no_source_change",
        ObservationAccounting::AuditOnly { .. } => "audit_only",
    }
}

fn occurrence_kind_wire(occurrence: &RecordedOccurrence) -> &'static str {
    match occurrence {
        RecordedOccurrence::SourceSighting { .. } => "source_sighting",
        RecordedOccurrence::UnadmittedTurn { .. } => "unadmitted_turn",
        RecordedOccurrence::InterTurnChange { .. } => "inter_turn_change",
        RecordedOccurrence::ObservedCheck { .. } => "observed_check",
    }
}

fn unadmitted_source_basis_path(
    occurrence: &RecordedOccurrence,
) -> Option<&'static [&'static str]> {
    match occurrence {
        RecordedOccurrence::SourceSighting { .. } => Some(&["occurrence", "source_basis"]),
        RecordedOccurrence::InterTurnChange { .. } | RecordedOccurrence::UnadmittedTurn { .. } => {
            Some(&["occurrence", "source_change", "sighting", "source_basis"])
        }
        RecordedOccurrence::ObservedCheck { .. } => None,
    }
}

/// Forward-maintained history for one `run_execution` feed.
#[derive(Default)]
struct RunForwardHistory {
    latest_work_event: Option<WorkEvent>,
    latest_claim_event: Option<WorkEvent>,
    run_end_positions: Vec<i64>,
    claim_release_positions: HashMap<WorkClaimId, Vec<i64>>,
    claim_epoch_events: HashMap<(ProjectId, ControlWorkBinding), Vec<(i64, ObjectId)>>,
    named_root_events: HashMap<WorkClaimId, Vec<(i64, ObjectId, NamedRootBindingEvent)>>,
    named_root_first_by_key: HashMap<(WorkClaimId, i64, NamedRootBindingKind), i64>,
    source: RunSourceState,
}

impl RunForwardHistory {
    fn latest_claim_epoch_at(
        &self,
        project_id: &ProjectId,
        binding: &ControlWorkBinding,
        cut: i64,
    ) -> Option<&ObjectId> {
        let entries = self
            .claim_epoch_events
            .get(&(project_id.clone(), binding.clone()))?;
        let index = entries.partition_point(|(pos, _)| *pos <= cut);
        index.checked_sub(1).map(|idx| &entries[idx].1)
    }

    fn latest_named_root_event_at(
        &self,
        claim_id: WorkClaimId,
        through: i64,
    ) -> Option<&(i64, ObjectId, NamedRootBindingEvent)> {
        let entries = self.named_root_events.get(&claim_id)?;
        let index = entries.partition_point(|(pos, _, _)| *pos <= through);
        index.checked_sub(1).map(|idx| &entries[idx])
    }

    fn latest_run_end_at(&self, through: i64) -> Option<i64> {
        let index = self
            .run_end_positions
            .partition_point(|pos| *pos <= through);
        index.checked_sub(1).map(|idx| self.run_end_positions[idx])
    }

    fn latest_claim_release_at(&self, claim_id: WorkClaimId, through: i64) -> Option<i64> {
        let entries = self.claim_release_positions.get(&claim_id)?;
        let index = entries.partition_point(|pos| *pos <= through);
        index.checked_sub(1).map(|idx| entries[idx])
    }

    fn named_root_state_at(&self, claim_id: WorkClaimId, through: i64) -> NamedRootState {
        let Some((position, _, event)) = self.latest_named_root_event_at(claim_id, through) else {
            return NamedRootState::NoRoot;
        };
        if event.kind == NamedRootBindingKind::Ended
            || self
                .latest_run_end_at(through)
                .is_some_and(|end| end > *position)
        {
            return NamedRootState::NoRoot;
        }
        match self
            .latest_claim_release_at(claim_id, through)
            .filter(|released| *released > *position)
        {
            Some(released_at_position) => NamedRootState::UnboundByRelease {
                last_generation: event.generation,
                released_at_position,
            },
            None => NamedRootState::Bound {
                workspace_id: event.workspace_id.clone(),
                generation: event.generation,
                named_at: event.named_at,
            },
        }
    }

    fn active_bound_root_at(
        &self,
        claim_id: WorkClaimId,
        through: i64,
    ) -> Option<&NamedRootBindingEvent> {
        let released = self.latest_claim_release_at(claim_id, through).unwrap_or(0);
        let (position, _, event) = self.latest_named_root_event_at(claim_id, through)?;
        (*position > released && event.kind == NamedRootBindingKind::Bound).then_some(event)
    }

    fn claim_epoch_is_latest(&self, binding: &ControlWorkBinding) -> bool {
        let item_holds = self.latest_work_event.as_ref().is_some_and(|event| {
            event.work.lifecycle == WorkLifecycle::Open
                && event.work.revision == binding.work_revision
                && event.work.active_run_id == Some(binding.run_id)
                && event.run.as_ref().is_some_and(|run| {
                    run.run_id == binding.run_id
                        && matches!(run.state, WorkRunState::Claimed | WorkRunState::Active)
                })
        });
        let claim_holds = self.latest_claim_event.as_ref().is_some_and(|event| {
            event.claim.as_ref().is_some_and(|claim| {
                claim.run_id == binding.run_id
                    && claim.claim_id == binding.claim_id
                    && claim.fence == binding.claim_fence
                    && claim.accepted_work_revision == binding.work_revision
                    && claim.state == WorkClaimState::Active
            })
        });
        item_holds && claim_holds
    }

    fn repeated_change(
        &self,
        binding: &ControlWorkBinding,
        change: &ObservedSourceChange,
        through: i64,
    ) -> Option<ObjectId> {
        let sighting = change.sighting()?;
        let basis = &sighting.source_basis;
        let root = self.active_bound_root_at(binding.claim_id, through);
        let newest = match root {
            Some(root)
                if basis.workspace_id == root.workspace_id
                    && basis.source_root_generation == Some(root.generation) =>
            {
                self.source
                    .latest_named_root_mutation
                    .get(&(root.workspace_id.clone(), root.generation))
            }
            _ => self
                .source
                .latest_mutation_in_workspace
                .get(&basis.workspace_id),
        };
        let (change_position, newest_change) = newest?;
        if newest_change
            .source_basis
            .as_ref()
            .is_none_or(|recorded| !recorded.identity.same_source(&basis.identity))
        {
            return None;
        }
        if root.is_none()
            && self
                .source
                .latest_unlocated_mutation_pos
                .is_some_and(|pos| pos > *change_position)
        {
            return None;
        }
        if self.source.moved_since_in_workspace(
            &basis.workspace_id,
            *change_position,
            &basis.identity,
        ) {
            return None;
        }
        (newest_change.binding.claim_id == binding.claim_id
            && newest_change
                .source_basis
                .as_ref()
                .is_some_and(|anchored| anchored.workspace_id == basis.workspace_id))
        .then(|| newest_change.record.clone())
    }

    fn decide_accounting(
        &self,
        finished_cut: Option<i64>,
        binding: &ControlWorkBinding,
        root_basis: &ObservationRootBasis,
        occurrence: &RecordedOccurrence,
        through: i64,
    ) -> ObservationAccounting {
        if finished_cut.is_some_and(|cut| cut <= through) {
            return ObservationAccounting::AuditOnly {
                reason: ObservationAuditReason::FinishedRun,
            };
        }
        if !self.claim_epoch_is_latest(binding) {
            return ObservationAccounting::AuditOnly {
                reason: ObservationAuditReason::HistoricalBinding,
            };
        }
        let state = self.named_root_state_at(binding.claim_id, through);
        let latest = self
            .latest_named_root_event_at(binding.claim_id, through)
            .map(|(_, id, _)| id.clone());
        if state != root_basis.state || latest != root_basis.latest_event {
            return ObservationAccounting::AuditOnly {
                reason: ObservationAuditReason::RootBasisMoved,
            };
        }
        if matches!(occurrence, RecordedOccurrence::SourceSighting { .. }) {
            return ObservationAccounting::Sighting {};
        }
        let Some(change) = occurrence.source_change() else {
            return ObservationAccounting::NoSourceChange {};
        };
        if let Some(anchor) = self.repeated_change(binding, change, through) {
            return ObservationAccounting::Repeat {
                source_change: anchor,
            };
        }
        ObservationAccounting::SourceChange {
            source_change: None,
        }
    }

    fn check_observation(
        &self,
        connection: &Connection,
        policy_cache: &mut HashMap<(ProjectPolicyEpoch, ObjectId, ObjectId), bool>,
        meta: &RunAuditMeta,
        own_position: i64,
        observation: &UnadmittedExecutionObservation,
    ) -> Result<bool, StoreError> {
        if observation.validate_recorded_shape().is_err()
            || observation.admission != ObservationAdmission::Unadmitted
        {
            return Ok(false);
        }
        match &observation.policy_basis {
            ObservationPolicyBasis::AuditOnly {} => {
                if observation.accounting
                    != (ObservationAccounting::AuditOnly {
                        reason: ObservationAuditReason::ExplicitAudit,
                    })
                {
                    return Ok(false);
                }
            }
            ObservationPolicyBasis::AccountIfEligible {
                project_policy_epoch,
                policy,
                obligation_rule_set,
            } => {
                let cache_key = (
                    *project_policy_epoch,
                    policy.clone(),
                    obligation_rule_set.clone(),
                );
                let coherent = if let Some(&cached) = policy_cache.get(&cache_key) {
                    cached
                } else {
                    let result = policy_basis_is_coherent_on(
                        connection,
                        *project_policy_epoch,
                        policy,
                        obligation_rule_set,
                    )?;
                    policy_cache.insert(cache_key, result);
                    result
                };
                if !coherent {
                    return Ok(false);
                }
            }
        }
        let binding = &observation.binding;
        let cut = observation.root_basis.capture_run_cut;
        if cut >= own_position
            || cut > meta.head_position
            || observation.project_id != meta.item_project_id
            || binding.work_id != meta.run_work_id
            || binding.root_execution_id != meta.run_root_execution_id
        {
            return Ok(false);
        }
        if self.latest_claim_epoch_at(&observation.project_id, binding, cut)
            != Some(&observation.claim_epoch_event)
        {
            return Ok(false);
        }
        let state_at_cut = self.named_root_state_at(binding.claim_id, cut);
        let latest_at_cut = self.latest_named_root_event_at(binding.claim_id, cut);
        if state_at_cut != observation.root_basis.state
            || latest_at_cut.map(|(_, id, _)| id) != observation.root_basis.latest_event.as_ref()
        {
            return Ok(false);
        }
        if let Some(sighting) = observation.occurrence.measured_sighting()
            && let (Some(generation), Some(state)) = (
                sighting.source_basis.source_root_generation,
                sighting.source_basis.source_root_state,
            )
        {
            let agrees = match state {
                SourceRootState::Named => matches!(
                    observation.root_basis.state,
                    NamedRootState::Bound { generation: bound, .. } if bound == generation
                ),
                SourceRootState::Ended => {
                    observation.root_basis.state == NamedRootState::NoRoot
                        && latest_at_cut.is_some_and(|(_, _, event)| {
                            event.generation == generation
                                && event.kind == NamedRootBindingKind::Ended
                        })
                }
            };
            if !agrees {
                return Ok(false);
            }
        }
        for check in observation.occurrence.checks() {
            if let Some(basis) = &check.check.source_basis
                && let (Some(generation), Some(state)) =
                    (basis.source_root_generation, basis.source_root_state)
            {
                let kind = match state {
                    SourceRootState::Named => NamedRootBindingKind::Bound,
                    SourceRootState::Ended => NamedRootBindingKind::Ended,
                };
                if self
                    .named_root_first_by_key
                    .get(&(binding.claim_id, generation, kind))
                    .is_none_or(|first_pos| *first_pos > cut)
                {
                    return Ok(false);
                }
            }
        }
        if matches!(
            observation.policy_basis,
            ObservationPolicyBasis::AccountIfEligible { .. }
        ) {
            let expected_accounting = self.decide_accounting(
                meta.finished_cut,
                binding,
                &observation.root_basis,
                &observation.occurrence,
                own_position - 1,
            );
            if expected_accounting != observation.accounting {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Precomputes `unadmitted_observation_is_consistent_on` for every
/// `unadmitted_execution_observation` on the given `run_execution` feeds in
/// one forward pass per run. Any run with corrupt or missing prerequisite rows
/// is left out of the map so callers fall back to per-record checking and
/// preserve exact error behavior.
pub(in crate::storage::work) fn verify_unadmitted_observations_for_runs(
    connection: &Connection,
    run_ids: &[String],
    imported_evidence_ids: &HashSet<String>,
) -> Result<HashMap<ObjectId, bool>, StoreError> {
    let mut results = HashMap::new();
    if run_ids.is_empty() {
        return Ok(results);
    }
    let mut policy_cache: HashMap<(ProjectPolicyEpoch, ObjectId, ObjectId), bool> = HashMap::new();
    let mut statement = connection.prepare(
        "SELECT entry.position, entry.object_kind, entry.object_id,
                object.object_kind, object.canonical_json
         FROM work_feed_entries entry
         LEFT JOIN objects object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'run_execution' AND entry.feed_id = ?1
           AND entry.object_kind IN (
               'work_event',
               'named_root_binding',
               'execution_observation',
               'unadmitted_execution_observation',
               'environment_evidence'
           )
         ORDER BY entry.position",
    )?;
    for run_id_str in run_ids {
        let Ok(run_id) = parse_work_run_id(run_id_str) else {
            continue;
        };
        let run_known: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_runs WHERE run_id = ?1)",
            [run_id_str.as_str()],
            |row| row.get(0),
        )?;
        if !run_known {
            continue;
        }
        let Ok(run) = load_work_run(connection, run_id) else {
            continue;
        };
        let Ok(item) = load_work_item(connection, run.work_id) else {
            continue;
        };
        let Ok(head) = current_run_feed_cut_on(connection, run_id) else {
            continue;
        };
        let Ok(finished_cut) = finished_run_cut_on(connection, run_id) else {
            continue;
        };
        let meta = RunAuditMeta {
            item_project_id: item.project_id,
            run_work_id: run.work_id,
            run_root_execution_id: run.root_execution_id,
            head_position: head.position,
            finished_cut,
        };
        let mut history = RunForwardHistory::default();
        let mut seen_unadmitted = HashSet::new();
        let mut rows = statement.query([run_id_str.as_str()])?;
        while let Some(row) = rows.next()? {
            let position: i64 = row.get(0)?;
            let entry_kind: String = row.get(1)?;
            let stored_id: String = row.get(2)?;
            let object_kind: Option<String> = row.get(3)?;
            let bytes: Option<Vec<u8>> = row.get(4)?;
            if imported_evidence_ids.contains(&stored_id) {
                break;
            }
            let (Some(id), Some(bytes)) = (ObjectId::from_stored(stored_id), bytes) else {
                break;
            };
            if object_kind.as_deref() != Some(entry_kind.as_str()) {
                break;
            }
            let Ok(object) = CanonicalObject::stored(&id, bytes) else {
                break;
            };
            if !json_wire::depth_within_sqlite_limit(object.bytes())
                || json_wire::has_non_rfc_or_nul_escape(object.bytes())
            {
                break;
            }
            match entry_kind.as_str() {
                "work_event" => {
                    let Ok(event) = object.decode::<WorkEvent>() else {
                        break;
                    };
                    if !json_wire::raw_i64_equals(
                        object.bytes(),
                        &["work", "revision"],
                        event.work.revision,
                    ) {
                        break;
                    }
                    match &event.claim {
                        Some(claim_ref) => {
                            let claim_is_object = matches!(
                                json_wire::first_path_raw_slice(object.bytes(), &["claim"]),
                                Ok(Some(raw)) if raw.first() == Some(&b'{')
                            );
                            if !claim_is_object
                                || !claim_id_field_is_canonical(
                                    object.bytes(),
                                    &["claim", "claim_id"],
                                    claim_ref.claim_id,
                                )
                                || !json_wire::raw_i64_equals(
                                    object.bytes(),
                                    &["claim", "fence"],
                                    claim_ref.fence,
                                )
                            {
                                break;
                            }
                        }
                        None => {
                            if !matches!(
                                json_wire::first_path_raw_slice(object.bytes(), &["claim"]),
                                Ok(None | Some(b"null"))
                            ) {
                                break;
                            }
                        }
                    }
                    let Ok(first_kind_raw) =
                        json_wire::first_path_raw_slice(object.bytes(), &["transition", "kind"])
                    else {
                        break;
                    };
                    let sql_is_run_end =
                        matches!(first_kind_raw, Some(b"\"completed\"" | b"\"disposed\""));
                    let typed_is_run_end = matches!(
                        event.transition,
                        WorkTransition::Completed { .. } | WorkTransition::Disposed { .. }
                    );
                    let sql_is_released = matches!(first_kind_raw, Some(b"\"released\""));
                    let typed_is_released =
                        matches!(event.transition, WorkTransition::Released { .. });
                    if sql_is_run_end != typed_is_run_end || sql_is_released != typed_is_released {
                        break;
                    }
                    if let WorkTransition::Released { claim_id, .. } = event.transition {
                        if !claim_id_field_is_canonical(
                            object.bytes(),
                            &["transition", "claim_id"],
                            claim_id,
                        ) {
                            break;
                        }
                        history
                            .claim_release_positions
                            .entry(claim_id)
                            .or_default()
                            .push(position);
                    }
                    if typed_is_run_end {
                        history.run_end_positions.push(position);
                    }
                    if let (Some(run_ref), Some(claim_ref)) = (&event.run, &event.claim) {
                        let candidate = ControlWorkBinding {
                            root_execution_id: run_ref.root_execution_id,
                            work_id: event.work_id,
                            work_revision: event.work.revision,
                            run_id: run_ref.run_id,
                            claim_id: claim_ref.claim_id,
                            claim_fence: claim_ref.fence,
                        };
                        if records_claim_epoch(&event, &event.project_id, &candidate) {
                            history
                                .claim_epoch_events
                                .entry((event.project_id.clone(), candidate))
                                .or_default()
                                .push((position, id));
                        }
                    }
                    if event.claim.is_some() {
                        history.latest_claim_event = Some(event.clone());
                    }
                    history.latest_work_event = Some(event);
                }
                "named_root_binding" => {
                    let Ok(event) = object.decode::<NamedRootBindingEvent>() else {
                        break;
                    };
                    let kind_wire = match event.kind {
                        NamedRootBindingKind::Bound => "bound",
                        NamedRootBindingKind::Ended => "ended",
                    };
                    if !claim_id_field_is_canonical(object.bytes(), &["claim_id"], event.claim_id)
                        || !json_wire::raw_i64_equals(
                            object.bytes(),
                            &["generation"],
                            event.generation,
                        )
                        || !json_wire::raw_string_equals(object.bytes(), &["kind"], kind_wire)
                        || !json_wire::raw_decoded_string_equals(
                            object.bytes(),
                            &["workspace_id"],
                            &event.workspace_id,
                        )
                    {
                        break;
                    }
                    history
                        .named_root_first_by_key
                        .entry((event.claim_id, event.generation, event.kind))
                        .or_insert(position);
                    history
                        .named_root_events
                        .entry(event.claim_id)
                        .or_default()
                        .push((position, id, event));
                }
                "execution_observation" => {
                    let Ok(observation) = object.decode::<ExecutionObservation>() else {
                        break;
                    };
                    if !json_wire::raw_bool_equals(
                        object.bytes(),
                        &["source_changed"],
                        observation.source_changed,
                    ) {
                        break;
                    }
                    let source_obs = SourceObservation::admitted(id, &observation);
                    match source_obs.source_basis.as_ref() {
                        Some(basis) => {
                            if !source_basis_fields_are_canonical(
                                object.bytes(),
                                &["source_basis"],
                                basis,
                            ) {
                                break;
                            }
                        }
                        None => {
                            if !matches!(
                                json_wire::first_path_raw_slice(object.bytes(), &["source_basis"]),
                                Ok(None | Some(b"null"))
                            ) {
                                break;
                            }
                        }
                    }
                    if !history
                        .source
                        .record_source_observation(position, source_obs)
                    {
                        break;
                    }
                }
                "environment_evidence" => {
                    let Ok(evidence) = object.decode::<EnvironmentEvidence>() else {
                        break;
                    };
                    let basis: VerificationSourceBasis = evidence.source_basis.clone().into();
                    if !source_basis_fields_are_canonical(object.bytes(), &["source_basis"], &basis)
                    {
                        break;
                    }
                    if !history
                        .source
                        .record_environment_evidence(position, &evidence)
                    {
                        break;
                    }
                }
                super::UNADMITTED_OBSERVATION_KIND => {
                    if !seen_unadmitted.insert(id.clone()) {
                        results.remove(&id);
                        break;
                    }
                    let Ok(observation) = object.decode::<UnadmittedExecutionObservation>() else {
                        break;
                    };
                    if !claim_id_field_is_canonical(
                        object.bytes(),
                        &["binding", "claim_id"],
                        observation.binding.claim_id,
                    ) || !json_wire::raw_string_equals(
                        object.bytes(),
                        &["accounting", "kind"],
                        accounting_kind_wire(&observation.accounting),
                    ) || !json_wire::raw_string_equals(
                        object.bytes(),
                        &["occurrence", "kind"],
                        occurrence_kind_wire(&observation.occurrence),
                    ) {
                        break;
                    }
                    let sql_counts_as_source_record = matches!(
                        observation.accounting,
                        ObservationAccounting::SourceChange { .. }
                            | ObservationAccounting::Repeat { .. }
                            | ObservationAccounting::Sighting { .. }
                    );
                    let source_obs = SourceObservation::unadmitted(id.clone(), &observation);
                    if sql_counts_as_source_record && source_obs.is_none() {
                        // Non-canonical combination where SQL SOURCE_RECORD_SQL includes
                        // the row but typed SourceObservation::unadmitted rejects it;
                        // fall back to the per-record SQL checker for this and later rows.
                        break;
                    }
                    if let Some(obs) = &source_obs {
                        match obs.source_basis.as_ref() {
                            Some(basis) => {
                                if unadmitted_source_basis_path(&observation.occurrence).is_none_or(
                                    |path| {
                                        !source_basis_fields_are_canonical(
                                            object.bytes(),
                                            path,
                                            basis,
                                        )
                                    },
                                ) {
                                    break;
                                }
                            }
                            None => {
                                if let Some(path) =
                                    unadmitted_source_basis_path(&observation.occurrence)
                                    && !matches!(
                                        json_wire::first_path_raw_slice(object.bytes(), path),
                                        Ok(None | Some(b"null"))
                                    )
                                {
                                    break;
                                }
                            }
                        }
                    }
                    if observation.binding.run_id == run_id {
                        let consistent = history.check_observation(
                            connection,
                            &mut policy_cache,
                            &meta,
                            position,
                            &observation,
                        )?;
                        results.insert(id, consistent);
                    }
                    if let Some(source_obs) = source_obs
                        && !history
                            .source
                            .record_source_observation(position, source_obs)
                    {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(results)
}

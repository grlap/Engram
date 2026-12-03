//! Ephemeral live currency for native registered commit evidence. Capture
//! immutable DB facts, read Git without a transaction, then revalidate those
//! facts when the decision consumes the measurement. Historical reads use no
//! such context and never consult the filesystem.

use super::{
    feeds::{latest_named_root_binding_on, load_typed_work_object},
    load_verification_producer_on,
    query::{load_work_item, on_one_snapshot},
};
use crate::storage::{SqliteStore, StoreError};
use crate::{
    ObjectId,
    domain::{
        ExecutionOutcome, NamedRootBindingKind, VerificationEvidence, VerificationSourceIdentity,
        WorkId, WorkRunId,
    },
};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;

struct Candidate {
    id: ObjectId,
    position: i64,
    evidence: VerificationEvidence,
    root: Option<ObjectId>,
}

impl Candidate {
    fn is_commit(&self) -> bool {
        self.evidence
            .source_basis
            .legacy_revision()
            .is_some_and(|revision| revision.starts_with("git-commit:"))
    }

    fn is_live(&self) -> bool {
        self.is_commit() || self.evidence.source_basis.source_id().is_some()
    }
}

struct Measurement {
    source_id: crate::source::SourceId,
    measured_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Default)]
pub(in crate::storage) struct LiveCurrency {
    work: Option<(WorkId, WorkRunId, i64)>,
    candidates: Vec<Candidate>,
    roots: BTreeMap<String, Result<Measurement, String>>,
}

impl LiveCurrency {
    pub(in crate::storage) fn measure(
        store: &SqliteStore,
        work: WorkId,
        run: WorkRunId,
    ) -> Result<Self, StoreError> {
        // This assertion prevents an accidental new caller from moving the
        // filesystem operation into a long-running SQLite transaction.
        if !store.connection.is_autocommit() {
            return Err(StoreError::InvalidWorkProjection(
                "live Git currency must be measured outside a SQLite transaction".into(),
            ));
        }
        let mut result = on_one_snapshot(&store.connection, |connection| {
            let item = load_work_item(connection, work)?;
            let mut statement = connection.prepare(
                "SELECT entry.object_id, entry.position FROM work_feed_entries entry JOIN objects object ON object.object_id=entry.object_id WHERE entry.feed_kind='run_execution' AND entry.feed_id=?1 AND object.object_kind='verification_evidence' ORDER BY entry.position")?;
            let ids = statement
                .query_map(params![run.0.to_string()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut candidates = Vec::new();
            for (id, position) in ids {
                let id =
                    ObjectId::from_stored(id.clone()).ok_or(StoreError::InvalidStoredKey(id))?;
                let evidence: VerificationEvidence =
                    load_typed_work_object(connection, &id, "verification_evidence")?;
                let producer = load_verification_producer_on(connection, &evidence)?;
                if producer.registered_git_basis(&evidence).is_none()
                    && producer.registered_source_id_basis(&evidence).is_none()
                {
                    continue;
                }
                let root = latest_named_root_binding_on(
                    connection,
                    run,
                    evidence.binding.claim_id,
                    i64::MAX,
                )?
                .filter(|(_, _, event)| {
                    event.kind == NamedRootBindingKind::Bound
                        && event.workspace_id == evidence.source_basis.workspace_id
                        && Some(event.generation) == evidence.source_basis.source_root_generation
                })
                .map(|(_, id, _)| id);
                candidates.push(Candidate {
                    id,
                    position,
                    evidence,
                    root,
                });
            }
            Ok(Self {
                work: Some((work, run, item.revision)),
                candidates,
                roots: BTreeMap::new(),
            })
        })?;
        for candidate in result
            .candidates
            .iter()
            .filter(|candidate| candidate.is_live() && candidate.root.is_some())
        {
            let workspace = &candidate.evidence.source_basis.workspace_id;
            result.roots.entry(workspace.clone()).or_insert_with(|| {
                // Inside an operation's deadline the read uses that exact
                // absolute instant directly, without re-anchoring a remaining
                // duration against a later clock read.
                let observation =
                    if let Some(deadline) = crate::storage::operation_deadline::current() {
                        let now = crate::storage::operation_deadline::now();
                        if now >= deadline {
                            return Err("the operation's time limit ended before the source read"
                                .to_owned());
                        }
                        let cap = now
                            .checked_add(crate::source::MAX_BUDGET)
                            .map_or(deadline, |max| deadline.min(max));
                        crate::source::inspect_until(std::path::Path::new(workspace), cap)
                    } else {
                        crate::source::inspect(
                            std::path::Path::new(workspace),
                            crate::source::MAX_BUDGET,
                        )
                    };
                observation
                    .source_id
                    .map(|source_id| Measurement {
                        source_id,
                        measured_at: chrono::Utc::now(),
                    })
                    .ok_or_else(|| {
                        observation.refusal.map_or_else(
                            || "source identity unavailable".into(),
                            |refusal| refusal.message,
                        )
                    })
            });
        }
        Ok(result)
    }

    /// This operation's measurement of `workspace`, when it was taken for a
    /// live check sampled on exactly the named-root binding `root`. An error
    /// is a measurement that found no source identity, with its reason.
    pub(in crate::storage) fn observed_source(
        &self,
        root: &ObjectId,
        workspace: &str,
    ) -> Option<Result<&crate::source::SourceId, &str>> {
        let measured = self.roots.get(workspace)?;
        self.candidates
            .iter()
            .any(|candidate| {
                candidate.is_live()
                    && candidate.root.as_ref() == Some(root)
                    && candidate.evidence.source_basis.workspace_id == workspace
            })
            .then(|| {
                measured
                    .as_ref()
                    .map(|measurement| &measurement.source_id)
                    .map_err(String::as_str)
            })
    }

    fn is_current(&self, candidate: &Candidate) -> bool {
        let basis = &candidate.evidence.source_basis;
        self.roots
            .get(&basis.workspace_id)
            .and_then(|result| result.as_ref().ok())
            .is_some_and(|measured| basis.matches_measured_input(&measured.source_id))
    }

    /// The sole live commit currency decision. `false` means the record
    /// belongs to another evidence lane, never that an unavailable root passed.
    pub(super) fn check_on(
        &self,
        connection: &Connection,
        id: &ObjectId,
    ) -> Result<bool, StoreError> {
        self.check_input_on(connection, id, None)
    }

    /// Recovery has already checked newer registered outcomes in this transaction.
    pub(super) fn check_citable_on(
        &self,
        connection: &Connection,
        id: &ObjectId,
        position: i64,
    ) -> Result<bool, StoreError> {
        self.check_input_on(connection, id, Some(position))
    }

    fn check_input_on(
        &self,
        connection: &Connection,
        id: &ObjectId,
        checked_position: Option<i64>,
    ) -> Result<bool, StoreError> {
        let evidence: VerificationEvidence =
            load_typed_work_object(connection, id, "verification_evidence")?;
        let producer = load_verification_producer_on(connection, &evidence)?;
        let shared = producer.registered_source_id_basis(&evidence);
        if shared.is_none()
            && producer
                .registered_git_basis(&evidence)
                .is_none_or(|basis| !basis.source_revision.starts_with("git-commit:"))
        {
            return Ok(false);
        }
        let work = evidence.binding.work_id;
        let refused = |reason: String| StoreError::WorkCompletionRefused { work, reason };
        let Some((sampled_work, sampled_run, revision)) = self.work else {
            return Ok(false);
        };
        let item = load_work_item(connection, work)?;
        if work != sampled_work
            || evidence.binding.run_id != sampled_run
            || item.active_run_id != Some(sampled_run)
            || item.revision != revision
        {
            return Err(refused(
                "the work/run binding changed during the Git read; read the current item and retry"
                    .into(),
            ));
        }
        let candidate = match checked_position {
            Some(position) => self
                .candidates
                .binary_search_by_key(&position, |candidate| candidate.position)
                .ok()
                .map(|index| &self.candidates[index]),
            None => self.candidates.iter().find(|candidate| &candidate.id == id),
        }
            .filter(|candidate| &candidate.id == id && candidate.evidence == evidence)
            .ok_or_else(|| refused("the selected registered check changed during the Git read; retry with current evidence".into()))?;
        let root = latest_named_root_binding_on(
            connection,
            sampled_run,
            evidence.binding.claim_id,
            i64::MAX,
        )?;
        if candidate.root.is_none()
            || root.as_ref().map(|(_, id, _)| id) != candidate.root.as_ref()
            || root
                .as_ref()
                .is_none_or(|(_, _, event)| event.kind != NamedRootBindingKind::Bound)
        {
            return Err(refused("the registered check's named root is unavailable or has been rebound; name the intended root and run a new check".into()));
        }
        let input_matches = shared.map_or_else(
            || {
                evidence
                    .source_basis
                    .legacy_revision()
                    .is_some_and(|revision| {
                        producer.matches_registered_git_input(&evidence, revision) == Some(true)
                    })
            },
            |basis| basis == &evidence.source_basis,
        );
        if !input_matches
            || producer.outcome != ExecutionOutcome::Succeeded
            || producer.run_outcome != Some(ExecutionOutcome::Succeeded)
        {
            return Err(refused(
                "the registered run did not pass on an eligible input; run a passing check".into(),
            ));
        }
        if checked_position.is_none() {
            refuse_newer_failed_on(connection, id, &evidence, i64::MAX)?;
        }
        let workspace = &evidence.source_basis.workspace_id;
        let current = &self
            .roots
            .get(workspace)
            .ok_or_else(|| refused("the registered source root was not measured; retry".into()))?
            .as_ref()
            .map_err(|reason| {
                refused(format!(
                    "registered root {workspace} is unavailable: {reason}; restore access and retry"
                ))
            })?
            .source_id;
        if let Some(expected) = evidence.source_basis.source_id() {
            match expected.compare(current) {
                Some(true) => return Ok(true),
                Some(false) => return Err(refused("the named root's full source_id changed since the registered check; run a check on the current source state".into())),
                None => return Err(refused("the named root and registered check use incomparable source_id formats; run a check on the current source state".into())),
            }
        }
        // An existing commit-only check can still be evaluated against the
        // clean/commit facts from the shared observation.
        if !current.is_clean() {
            let child_reason = current
                .git_delta
                .as_ref()
                .and_then(|delta| {
                    delta
                        .gitlinks
                        .iter()
                        .find(|link| {
                            link.index_pin != link.checkout_head || link.head_pin != link.index_pin
                        })
                        .or_else(|| delta.gitlinks.first())
                })
                .map_or_else(String::new, |link| {
                    let reason = if link.head_pin != link.index_pin {
                        "index pin differs from the committed pin"
                    } else if link.index_pin != link.checkout_head {
                        "HEAD differs from its pin"
                    } else {
                        "working tree is dirty"
                    };
                    format!(" (submodule {:?}: {reason})", link.path)
                });
            return Err(refused(format!(
                "registered root {} is dirty{child_reason}; commit or revert the changes and run a check on the intended commit",
                evidence.source_basis.workspace_id
            )));
        }
        if evidence
            .source_basis
            .legacy_revision()
            .and_then(|revision| revision.strip_prefix("git-commit:"))
            != Some(current.commit.as_str())
        {
            return Err(refused(format!(
                "registered check ran on {}, but the named root is at git-commit:{}; run a check on the current commit",
                evidence.source_basis.legacy_revision().unwrap_or_default(),
                current.commit
            )));
        }
        Ok(true)
    }

    pub(super) fn active(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn require_declared_on(
        &self,
        connection: &Connection,
        identity: Option<&VerificationSourceIdentity>,
        cut: i64,
    ) -> Result<bool, StoreError> {
        if !self.candidates.iter().any(Candidate::is_live) {
            if let Some((work, run, _)) = self.work {
                let entered = has_committed_run_on(connection, run, cut)?;
                if entered {
                    return Err(StoreError::WorkCompletionRefused {
                        work,
                        reason: "the registered committed-input run supplied no executed check; run a passing check on the intended commit before evaluating".into(),
                    });
                }
            }
            return Ok(false);
        }
        let work = self.work.expect("measured candidate scope").0;
        let Some(identity) = identity.filter(|identity| {
            matches!(identity, VerificationSourceIdentity::SourceId { .. })
                || identity
                    .legacy_revision()
                    .is_some_and(|revision| revision.starts_with("git-commit:"))
        }) else {
            return Err(StoreError::WorkCompletionRefused {
                work,
                reason: if self
                    .candidates
                    .iter()
                    .any(|candidate| candidate.evidence.source_basis.source_id().is_some())
                {
                    "this run has registered source_id evidence; declare the complete source_id before evaluating".into()
                } else {
                    "this run has only committed-input evidence, which cannot back a new evaluation; run a check with a source_id input and declare its complete source_id before evaluating".into()
                },
            });
        };
        if !self.matching_on(connection, identity, cut)? {
            return Err(StoreError::WorkCompletionRefused {
                work,
                reason: if identity.source_id().is_some() {
                    "no registered check at the evaluated cut passed on the declared source_id; run a passing check with a source_id input on the intended source"
                } else {
                    "no registered check at the evaluated cut tested the declared commit; run a passing check on the intended current commit"
                }.into(),
            });
        }
        Ok(true)
    }

    pub(super) fn select_on(
        &self,
        connection: &Connection,
        requirement: &crate::domain::VerificationRequirement,
        cut: i64,
    ) -> Result<Option<crate::domain::RegisteredInputDecision>, StoreError> {
        let relevant = |candidate: &&Candidate| {
            candidate.evidence.check_kind == requirement.check_kind
                && requirement
                    .check_fingerprint
                    .as_ref()
                    .is_none_or(|required| required == &candidate.evidence.check_fingerprint)
        };
        // A later registered staged check keeps the existing staged lane.
        // An older commit check must not impose its live-root refusal on it.
        for candidate in self.candidates.iter().rev().filter(relevant) {
            let position = super::feeds::run_feed_position_for_object_on(
                connection,
                candidate.evidence.binding.run_id,
                &candidate.id,
            )?
            .position;
            if position <= cut {
                if !candidate.is_live() {
                    return Ok(None);
                }
                break;
            }
        }
        // Select the newest relevant result at the measured commit, not a
        // result at a different commit the worktree has since left behind.
        for candidate in self
            .candidates
            .iter()
            .rev()
            .filter(|candidate| candidate.is_live())
            .filter(relevant)
            .filter(|candidate| self.is_current(candidate))
        {
            let position = super::feeds::run_feed_position_for_object_on(
                connection,
                candidate.evidence.binding.run_id,
                &candidate.id,
            )?
            .position;
            if position <= cut {
                return self.decision_on(connection, &candidate.id);
            }
        }
        // If there is evidence but none at the current clean input, name the
        // real dirty/unavailable/wrong-commit refusal rather than going legacy.
        for candidate in self
            .candidates
            .iter()
            .rev()
            .filter(|candidate| candidate.is_live())
            .filter(relevant)
        {
            let position = super::feeds::run_feed_position_for_object_on(
                connection,
                candidate.evidence.binding.run_id,
                &candidate.id,
            )?
            .position;
            if position <= cut {
                return self.decision_on(connection, &candidate.id);
            }
        }
        Ok(None)
    }

    pub(super) fn decision_on(
        &self,
        connection: &Connection,
        id: &ObjectId,
    ) -> Result<Option<crate::domain::RegisteredInputDecision>, StoreError> {
        if !self.check_on(connection, id)? {
            return Ok(None);
        }
        let candidate = self
            .candidates
            .iter()
            .find(|candidate| &candidate.id == id)
            .expect("checked candidate");
        Ok(Some(crate::domain::RegisteredInputDecision {
            verification: id.clone(),
            named_root_binding: candidate.root.clone().expect("checked root"),
            source: if let Some(source_id) = candidate.evidence.source_basis.source_id() {
                crate::domain::RegisteredDecisionSource::SourceId {
                    source_id: source_id.clone(),
                }
            } else {
                // Stored commit checks still reconstruct their historical decision.
                crate::domain::RegisteredDecisionSource::Legacy {
                    source_revision: candidate
                        .evidence
                        .source_basis
                        .legacy_revision()
                        .expect("checked legacy input")
                        .to_owned(),
                    clean: true,
                }
            },
            measured_at: self
                .roots
                .get(&candidate.evidence.source_basis.workspace_id)
                .and_then(|result| result.as_ref().ok())
                .expect("checked measurement")
                .measured_at,
        }))
    }

    /// Optional accounting of a source-change obligation. A stale or failed
    /// unrelated check must not turn a recording-only obligation into a gate.
    /// Required criterion selection continues to use `select_on`.
    pub(super) fn select_current_on(
        &self,
        connection: &Connection,
        requirement: &crate::domain::VerificationRequirement,
        cut: i64,
    ) -> Result<Option<crate::domain::RegisteredInputDecision>, StoreError> {
        for candidate in self.candidates.iter().rev().filter(|candidate| {
            candidate.is_live()
                && candidate.root.is_some()
                && candidate.evidence.check_kind == requirement.check_kind
                && requirement
                    .check_fingerprint
                    .as_ref()
                    .is_none_or(|required| required == &candidate.evidence.check_fingerprint)
                && self.is_current(candidate)
        }) {
            let position = super::feeds::run_feed_position_for_object_on(
                connection,
                candidate.evidence.binding.run_id,
                &candidate.id,
            )?
            .position;
            if position <= cut
                && passing_candidate_on(connection, candidate)?
                && let Some(decision) = self.decision_on(connection, &candidate.id)?
            {
                return Ok(Some(decision));
            }
        }
        Ok(None)
    }

    pub(super) fn matching_decision_on(
        &self,
        connection: &Connection,
        identity: &VerificationSourceIdentity,
        through: i64,
    ) -> Result<Option<crate::domain::RegisteredInputDecision>, StoreError> {
        for candidate in self.candidates.iter().rev().filter(|candidate| {
            candidate
                .evidence
                .source_basis
                .identity
                .same_source(identity)
        }) {
            let position = super::feeds::run_feed_position_for_object_on(
                connection,
                candidate.evidence.binding.run_id,
                &candidate.id,
            )?;
            if position.position <= through {
                if !passing_candidate_on(connection, candidate)? {
                    continue;
                }
                if let Some(decision) = self.decision_on(connection, &candidate.id)? {
                    return Ok(Some(decision));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn matching_on(
        &self,
        connection: &Connection,
        identity: &VerificationSourceIdentity,
        through: i64,
    ) -> Result<bool, StoreError> {
        Ok(self
            .matching_decision_on(connection, identity, through)?
            .is_some())
    }
}

pub(super) fn has_committed_run_on(
    connection: &Connection,
    run: WorkRunId,
    cut: i64,
) -> Result<bool, StoreError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_feed_entries entry JOIN objects object ON object.object_id=entry.object_id WHERE entry.feed_kind='run_execution' AND entry.feed_id=?1 AND entry.position<=?2 AND object.object_kind='registered_host_run' AND json_extract(object.canonical_json, '$.request.input.kind') IN ('commit','source_id'))",
        params![run.0.to_string(), cut], |row| row.get(0))?)
}

/// Validate recorded provenance only. No filesystem read, discovery of a
/// replacement check, or source-report currency rule belongs in reconstruction.
pub(super) fn validate_decision_on(
    connection: &Connection,
    decision: &crate::domain::RegisteredInputDecision,
    work: WorkId,
    run: WorkRunId,
    cut: i64,
    requirement: Option<&crate::domain::VerificationRequirement>,
) -> Result<VerificationEvidence, StoreError> {
    let evidence: VerificationEvidence =
        load_typed_work_object(connection, &decision.verification, "verification_evidence")?;
    let producer = load_verification_producer_on(connection, &evidence)?;
    let root: crate::domain::NamedRootBindingEvent = load_typed_work_object(
        connection,
        &decision.named_root_binding,
        "named_root_binding",
    )?;
    let evidence_position =
        super::feeds::run_feed_position_for_object_on(connection, run, &decision.verification)?
            .position;
    let producer_position = super::feeds::run_feed_position_for_object_on(
        connection,
        run,
        &evidence.producer_observation,
    )?
    .position;
    let root_position = super::feeds::run_feed_position_for_object_on(
        connection,
        run,
        &decision.named_root_binding,
    )?
    .position;
    validate_decision_facts(
        DecisionFacts {
            decision,
            evidence: &evidence,
            producer: &producer,
            root: &root,
            work,
            run,
            cut,
            evidence_position,
            producer_position,
            root_position,
            requirement,
        },
        || {
            Ok(
                latest_named_root_binding_on(connection, run, root.claim_id, cut)?
                    .as_ref()
                    .map(|(_, id, _)| id)
                    == Some(&decision.named_root_binding),
            )
        },
    )?;
    refuse_newer_failed_on(connection, &decision.verification, &evidence, cut)?;
    Ok(evidence)
}

/// Immutable proof fields; original feed positions remain in their own scope.
#[derive(Clone, Copy)]
pub(crate) struct DecisionFacts<'a> {
    pub(crate) decision: &'a crate::domain::RegisteredInputDecision,
    pub(crate) evidence: &'a VerificationEvidence,
    pub(crate) producer: &'a crate::domain::VerificationProducerFacts,
    pub(crate) root: &'a crate::domain::NamedRootBindingEvent,
    pub(crate) work: WorkId,
    pub(crate) run: WorkRunId,
    pub(crate) cut: i64,
    pub(crate) evidence_position: i64,
    pub(crate) producer_position: i64,
    pub(crate) root_position: i64,
    pub(crate) requirement: Option<&'a crate::domain::VerificationRequirement>,
}

pub(crate) fn validate_decision_facts(
    facts: DecisionFacts<'_>,
    latest_root: impl FnOnce() -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    let DecisionFacts {
        decision,
        evidence,
        producer,
        root,
        work,
        run,
        cut,
        evidence_position,
        producer_position,
        root_position,
        requirement,
    } = facts;
    let invalid = || {
        StoreError::InvalidWorkProjection(
        "registered input decision does not bind a clean, passed check and its exact named root at the recorded cut".into())
    };
    let identity_matches = match &decision.source {
        crate::domain::RegisteredDecisionSource::Legacy {
            source_revision,
            clean,
        } => {
            *clean
                && source_revision.starts_with("git-commit:")
                && producer.matches_registered_git_input(evidence, source_revision) == Some(true)
        }
        crate::domain::RegisteredDecisionSource::SourceId { source_id } => {
            producer
                .registered_source_id_basis(evidence)
                .is_some_and(|basis| basis == &evidence.source_basis)
                && evidence.source_basis.source_id() == Some(source_id)
        }
    };
    if !identity_matches
        || evidence.binding.work_id != work
        || evidence.binding.run_id != run
        || evidence_position > cut
        || producer_position > cut
        || root_position > cut
        || root.project_id != evidence.project_id
        || root.work_id != work
        || root.run_id != run
        || root.root_execution_id != evidence.binding.root_execution_id
        || root.claim_id != evidence.binding.claim_id
        || root.kind != NamedRootBindingKind::Bound
        || !latest_root()?
    {
        return Err(invalid());
    }
    let selected = crate::domain::VerificationRequirement {
        check_kind: evidence.check_kind,
        check_fingerprint: Some(evidence.check_fingerprint.clone()),
    };
    crate::control::match_verification_evidence(&crate::control::VerificationEvidenceMatchInput {
        judged_basis: evidence.source_basis.legacy_basis().as_ref(),
        candidate_kind: crate::domain::WorkEvidenceKind::Verification,
        evidence: Some(evidence),
        producer: Some(producer),
        latest_mutation: None,
        measured_sighting: None,
        named_root: Some(crate::control::NamedRootEvidenceMatch {
            workspace_id: &root.workspace_id,
            generation: root.generation,
            binding_position: root_position,
            latest_sighting: None,
            unknown_change_position: None,
        }),
        evidence_position,
        producer_position: Some(producer_position),
        requirement: requirement.unwrap_or(&selected),
    })
    .map_err(|_| invalid())?;
    Ok(())
}

fn refuse_newer_failed_on(
    connection: &Connection,
    selected: &ObjectId,
    evidence: &VerificationEvidence,
    cut: i64,
) -> Result<(), StoreError> {
    if let Some(id) = newer_failed_on(connection, selected, evidence, cut)? {
        return Err(newer_failure_refusal(evidence.binding.work_id, &id));
    }
    Ok(())
}

pub(super) fn newer_failure_refusal(work: WorkId, id: &ObjectId) -> StoreError {
    StoreError::WorkCompletionRefused {
        work,
        reason: format!(
            "a newer registered check {id} on this input did not pass; run a passing check after it"
        ),
    }
}

fn passing_candidate_on(
    connection: &Connection,
    candidate: &Candidate,
) -> Result<bool, StoreError> {
    let producer = load_verification_producer_on(connection, &candidate.evidence)?;
    Ok(
        candidate.evidence.result == crate::domain::VerificationResult::Passed
            && producer.outcome == ExecutionOutcome::Succeeded
            && producer.run_outcome == Some(ExecutionOutcome::Succeeded)
            && newer_failed_on(connection, &candidate.id, &candidate.evidence, i64::MAX)?.is_none(),
    )
}

fn newer_failed_on(
    connection: &Connection,
    selected: &ObjectId,
    evidence: &VerificationEvidence,
    cut: i64,
) -> Result<Option<ObjectId>, StoreError> {
    let at = super::feeds::run_feed_position_for_object_on(
        connection,
        evidence.binding.run_id,
        selected,
    )?
    .position;
    let mut statement = connection.prepare("SELECT entry.object_id FROM work_feed_entries entry JOIN objects object ON object.object_id=entry.object_id WHERE entry.feed_kind='run_execution' AND entry.feed_id=?1 AND entry.position>?2 AND entry.position<=?3 AND object.object_kind='verification_evidence' ORDER BY entry.position DESC")?;
    let ids = statement
        .query_map(
            params![evidence.binding.run_id.0.to_string(), at, cut],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let id = ObjectId::from_stored(id.clone()).ok_or(StoreError::InvalidStoredKey(id))?;
        let newer: VerificationEvidence =
            load_typed_work_object(connection, &id, "verification_evidence")?;
        if !same_registered_check(evidence, &newer) {
            continue;
        }
        let producer = load_verification_producer_on(connection, &newer)?;
        match registered_check_failed(&newer, &producer) {
            Some(true) => return Ok(Some(id)),
            Some(false) => break,
            None => {}
        }
    }
    Ok(None)
}

/// A newer check replaces a decision only for this exact check and source.
/// Kept separate from producer loading so native reads retain their order.
pub(crate) fn same_registered_check(
    selected: &VerificationEvidence,
    newer: &VerificationEvidence,
) -> bool {
    newer.check_kind == selected.check_kind
        && newer.check_fingerprint == selected.check_fingerprint
        && newer.source_basis == selected.source_basis
}

/// `None` leaves an unrelated producer out of the registered-check ordering.
/// A newer passing check also ends the search; an older failure cannot veto it.
pub(crate) fn registered_check_failed(
    evidence: &VerificationEvidence,
    producer: &crate::domain::VerificationProducerFacts,
) -> Option<bool> {
    (producer.registered_git_basis(evidence).is_some()
        || producer.registered_source_id_basis(evidence).is_some())
    .then_some(
        evidence.result != crate::domain::VerificationResult::Passed
            || producer.run_outcome != Some(ExecutionOutcome::Succeeded),
    )
}

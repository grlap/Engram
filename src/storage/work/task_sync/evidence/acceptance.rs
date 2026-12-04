//! Read retained historical proof; record a separate, explicitly requested use.

use super::{Connection, ObjectId, ProjectId, Result, invalid, object_on, params};
use crate::domain::{
    AcceptanceEvaluation, AcceptanceEvaluationPolicy, NamedRootBindingEvent, SourceObservation,
    VerificationSourceBasis,
};
use crate::task_sync::evidence::acceptance::{
    AcceptanceUseRefusal as Refusal, AcceptanceUseRequest, HistoricalProof,
};
use crate::task_sync::evidence::witnesses::{
    GoverningBasis, GoverningSnapshotWitness, OriginFeedCut,
};
use crate::{CanonicalObject, FeedId, WorkItem};
use serde::de::DeserializeOwned;

mod evaluation;
mod imported;
mod mark;
mod movement;
mod seal;
mod use_decision;
mod witness;

pub(crate) use use_decision::frozen_results_on;
pub(crate) use use_decision::qualify_consumption_on;
pub(crate) use use_decision::validate_retirement_on;
pub(super) use use_decision::{create_schema, rebuild, verify};

fn source_refusal(comparison: Option<bool>) -> Option<Refusal> {
    match comparison {
        Some(true) => None,
        Some(false) => Some(Refusal::SourceDiffers),
        None => Some(Refusal::IncomparableSourceIdFormats),
    }
}

use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

/// Structural non-prose metadata recorded for a withheld `work_event` row.
#[derive(Clone, Copy)]
struct WithheldWorkEvent {
    work_id: crate::WorkId,
    parent_id: Option<crate::WorkId>,
    child_requirement: crate::ChildRequirement,
}

enum RootWorkFeedRow<'a> {
    Present(i64, &'a ObjectId, &'a str),
    Withheld(WithheldWorkEvent),
}

/// All originals are resolved in one explicit origin, never by UUID alone.
#[derive(Clone, Copy)]
enum WithheldHandling {
    Refuse,
    SkipNonSourceObservations,
    SkipUnrelatedWork(crate::WorkId),
}

struct History<'a> {
    connection: &'a Connection,
    project: &'a ProjectId,
    request: &'a AcceptanceUseRequest,
    cuts: Vec<OriginFeedCut>,
    retiring: bool,
    decision_issuer: Option<ObjectId>,
    depth: usize,
    // A consumption fixes the entire historical qualification context. Nested
    // branches of this read share successful checks in the same SQLite snapshot.
    qualified_citations: Rc<RefCell<BTreeSet<(ObjectId, ObjectId)>>>,
}

impl<'a> History<'a> {
    fn new(
        connection: &'a Connection,
        project: &'a ProjectId,
        request: &'a AcceptanceUseRequest,
    ) -> Result<Self> {
        let mut history = Self {
            connection,
            project,
            request,
            cuts: Vec::new(),
            retiring: false,
            decision_issuer: None,
            depth: 0,
            qualified_citations: Rc::default(),
        };
        let mut feeds = Vec::new();
        for id in &request.origin_cuts {
            let cut: OriginFeedCut = history.load(id, "evidence_origin_feed_cut")?;
            if cut.source.origin != request.origin
                || cut.source.project_id != *project
                || feeds.contains(&cut.source.feed)
            {
                return Err(invalid(
                    "historical proof repeats or changes its origin feed scope",
                ));
            }
            feeds.push(cut.source.feed.clone());
            history.cuts.push(cut);
        }
        Ok(history)
    }

    fn nested<'b>(&'b self, request: &'b AcceptanceUseRequest) -> Result<History<'b>> {
        let mut nested = History::new(self.connection, self.project, request)?;
        nested.retiring = self.retiring;
        nested.depth = self.depth + 1;
        nested
            .qualified_citations
            .clone_from(&self.qualified_citations);
        nested.decision_issuer.clone_from(&self.decision_issuer);
        Ok(nested)
    }

    fn verification_supports(
        &self,
        id: &ObjectId,
        context: &super::verification::applicability::VerificationUse<'_>,
    ) -> Result<bool> {
        use super::verification::applicability;
        match &self.decision_issuer {
            Some(issuer) => {
                applicability::historical_decision_matches_on(self.connection, issuer, id, context)
            }
            None => applicability::eligible_for_on(self.connection, id, context),
        }
    }

    fn bytes(&self, id: &ObjectId, expected: &str) -> Result<Vec<u8>> {
        let (kind, bytes) = super::verification::applicability::qualified_bytes(
            self.connection,
            self.project,
            &self.request.origin,
            id,
        )?;
        if kind != expected {
            return Err(invalid("historical proof dependency kind differs"));
        }
        Ok(bytes)
    }

    fn load<T: DeserializeOwned>(&self, id: &ObjectId, kind: &str) -> Result<T> {
        Ok(serde_json::from_slice(&self.bytes(id, kind)?)?)
    }

    /// Reads an origin-qualified object from `objects` (proving it was
    /// retained in an evidence pack for `(self.project, self.request.origin)`)
    /// and validates its canonical JSON and typed body via
    /// `RecordEnvelope::from_canonical`. Returns `None` if absent, unqualified
    /// for this origin, if the stored kind disagrees, or if the bytes are
    /// malformed or noncanonical.
    fn verified_withheld_bytes(&self, id: &ObjectId, expected_kind: &str) -> Option<Vec<u8>> {
        let Ok((kind, bytes)) = super::verification::applicability::qualified_bytes(
            self.connection,
            self.project,
            &self.request.origin,
            id,
        ) else {
            return None;
        };
        if kind != expected_kind {
            return None;
        }
        let Ok(envelope) = crate::task_sync::evidence::RecordEnvelope::from_canonical(
            self.request.origin.clone(),
            id.clone(),
            expected_kind,
            bytes,
        ) else {
            return None;
        };
        Some(envelope.canonical_bytes().to_vec())
    }

    fn event_matches_feed(&self, feed: &FeedId, event: &crate::WorkEvent) -> bool {
        if event.project_id != *self.project {
            return false;
        }
        match feed {
            FeedId::Project(project) => event.project_id == *project,
            FeedId::RootWork(root) => event.root_id == *root,
            FeedId::RunExecution(run) => event.run_id == Some(*run),
        }
    }

    fn cut(&self, feed: &FeedId) -> Option<&OriginFeedCut> {
        self.cuts.iter().find(|cut| &cut.source.feed == feed)
    }

    fn known_head(&self, feed: &FeedId) -> Result<i64> {
        Ok(self.connection.query_row("SELECT COALESCE(MAX(position),0) FROM work_task_sync_evidence_feed_members WHERE project_id=?1 AND origin_id=?2 AND feed=?3",params![self.project.0,self.request.origin.as_str(),serde_json::to_string(feed)?],|row|row.get(0))?)
    }

    fn source_at(
        &self,
        feed: &FeedId,
        through: i64,
        root: &NamedRootBindingEvent,
    ) -> Result<Option<VerificationSourceBasis>> {
        if self
            .cut(feed)
            .is_none_or(|cut| through < 0 || through > cut.through)
        {
            return Err(invalid("historical source exceeds its witnessed feed cut"));
        }
        self.source_on_rows(feed, through, root)
    }

    fn current_source(
        &self,
        feed: &FeedId,
        root: &NamedRootBindingEvent,
    ) -> Result<Option<VerificationSourceBasis>> {
        if self.cut(feed).is_none() {
            return Err(invalid("historical source has no witnessed feed scope"));
        }
        self.source_on_rows(feed, self.known_head(feed)?, root)
    }

    fn source_on_rows(
        &self,
        feed: &FeedId,
        through: i64,
        root: &NamedRootBindingEvent,
    ) -> Result<Option<VerificationSourceBasis>> {
        let mut basis = None;
        let complete = self.walk_rows_with(
            feed,
            through,
            WithheldHandling::SkipNonSourceObservations,
            |_, id, kind| {
                let observation = match kind {
                    "execution_observation" => Some(SourceObservation::admitted(
                        id.clone(),
                        &self.load(id, kind)?,
                    )),
                    "unadmitted_execution_observation" => {
                        SourceObservation::unadmitted(id.clone(), &self.load(id, kind)?)
                    }
                    _ => None,
                };
                if let Some(observation) = observation
                    && observation.project_id == *self.project
                    && FeedId::RunExecution(observation.binding.run_id) == *feed
                    && observation.source_basis.as_ref().is_some_and(|source| {
                        crate::storage::work::acceptance_evaluation::source::within_named_root(
                            root, source,
                        )
                    })
                {
                    basis = observation.source_basis;
                }
                Ok(())
            },
        )?;
        if !complete {
            return Err(invalid("historical source feed contains an interior gap"));
        }
        Ok(basis)
    }

    fn member(&self, feed: &FeedId, id: &ObjectId, kind: &str, through: i64) -> Result<bool> {
        let Some(cut) = self.cut(feed) else {
            return Ok(false);
        };
        if through < 0 || through > cut.through {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_feed_members WHERE project_id=?1 AND origin_id=?2 AND feed=?3 AND object_id=?4 AND object_kind=?5 AND position<=?6 AND withheld_reason IS NULL)",
            params![self.project.0,self.request.origin.as_str(),serde_json::to_string(feed)?,id.as_str(),kind,through], |row|row.get(0))?)
    }

    /// Stream every interior row. A witness is not replaced by its endpoint.
    fn walk(
        &self,
        feed: &FeedId,
        through: i64,
        visit: impl FnMut(i64, &ObjectId, &str) -> Result<()>,
    ) -> Result<bool> {
        let Some(cut) = self.cut(feed) else {
            return Ok(false);
        };
        if through < 0 || cut.through < through {
            return Ok(false);
        }
        self.walk_rows(feed, through, visit)
    }

    /// Stream `work_event` rows on a feed, skipping withheld non-event bodies
    /// (such as completion checkpoints) and letting the caller decide whether a
    /// withheld `work_event`'s non-prose structural context can safely be skipped.
    /// Returning `Ok(false)` from `visit` aborts the walk and reports `Ok(false)`.
    fn walk_work_events_with_withheld(
        &self,
        feed: &FeedId,
        through: i64,
        mut visit: impl FnMut(RootWorkFeedRow<'_>) -> Result<bool>,
    ) -> Result<bool> {
        let Some(cut) = self.cut(feed) else {
            return Ok(false);
        };
        if through < 0 || cut.through < through {
            return Ok(false);
        }
        let mut statement = self.connection.prepare(
            "SELECT position,object_id,object_kind,withheld_reason,work_id,withheld_parent_id,withheld_child_requirement
             FROM work_task_sync_evidence_feed_members
             WHERE project_id=?1 AND origin_id=?2 AND feed=?3 AND position<=?4
             ORDER BY position",
        )?;
        let rows = statement.query_map(
            params![
                self.project.0,
                self.request.origin.as_str(),
                serde_json::to_string(feed)?,
                through
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )?;
        let mut previous = 0;
        for row in rows {
            let (position, id, kind, withheld_reason, row_work_id, row_parent_id, row_child_req) =
                row?;
            if position != previous + 1 {
                return Ok(false);
            }
            if withheld_reason.is_some() {
                let id = super::stored_id(id)?;
                let Some(bytes) = self.verified_withheld_bytes(&id, &kind) else {
                    return Ok(false);
                };
                if kind == "work_event" {
                    let Some(work_id) = row_work_id
                        .as_deref()
                        .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
                        .map(crate::WorkId)
                    else {
                        return Ok(false);
                    };
                    let parent_id = match row_parent_id.as_deref() {
                        Some(raw) => match uuid::Uuid::parse_str(raw) {
                            Ok(id) => Some(crate::WorkId(id)),
                            Err(_) => return Ok(false),
                        },
                        None => None,
                    };
                    let Some(child_requirement) = row_child_req
                        .as_deref()
                        .and_then(|raw| super::witnesses::parse_child_requirement(raw).ok())
                    else {
                        return Ok(false);
                    };
                    let event: crate::WorkEvent = serde_json::from_slice(&bytes)?;
                    if !self.event_matches_feed(feed, &event)
                        || event.work_id != work_id
                        || event.work.parent_id != parent_id
                        || event.work.child_requirement != child_requirement
                    {
                        return Ok(false);
                    }
                    if !visit(RootWorkFeedRow::Withheld(WithheldWorkEvent {
                        work_id: event.work_id,
                        parent_id: event.work.parent_id,
                        child_requirement: event.work.child_requirement,
                    }))? {
                        return Ok(false);
                    }
                }
                previous = position;
                continue;
            }
            let id = super::stored_id(id)?;
            self.bytes(&id, &kind)?;
            if !visit(RootWorkFeedRow::Present(position, &id, &kind))? {
                return Ok(false);
            }
            previous = position;
        }
        Ok(previous == through)
    }

    /// Later admitted facts can invalidate current use; an old requested cut
    /// cannot hide a later evaluator affiliation or a superseding verdict.
    fn walk_current(
        &self,
        feed: &FeedId,
        visit: impl FnMut(i64, &ObjectId, &str) -> Result<()>,
    ) -> Result<bool> {
        if self.cut(feed).is_none() {
            return Ok(false);
        }
        self.walk_rows(feed, self.known_head(feed)?, visit)
    }

    /// Stream current `work_event` rows for one task on a shared feed, skipping
    /// withheld rows that belong to other tasks (or non-event bodies) while
    /// refusing fail-closed if a withheld `work_event` belongs to `target_work`.
    fn walk_current_for_work(
        &self,
        feed: &FeedId,
        target_work: crate::WorkId,
        visit: impl FnMut(i64, &ObjectId, &str) -> Result<()>,
    ) -> Result<bool> {
        if self.cut(feed).is_none() {
            return Ok(false);
        }
        self.walk_rows_with(
            feed,
            self.known_head(feed)?,
            WithheldHandling::SkipUnrelatedWork(target_work),
            visit,
        )
    }

    fn walk_rows(
        &self,
        feed: &FeedId,
        through: i64,
        visit: impl FnMut(i64, &ObjectId, &str) -> Result<()>,
    ) -> Result<bool> {
        self.walk_rows_with(feed, through, WithheldHandling::Refuse, visit)
    }

    fn walk_rows_with(
        &self,
        feed: &FeedId,
        through: i64,
        withheld: WithheldHandling,
        mut visit: impl FnMut(i64, &ObjectId, &str) -> Result<()>,
    ) -> Result<bool> {
        let mut statement = self.connection.prepare(
            "SELECT position,object_id,object_kind,withheld_reason,work_id,withheld_parent_id,withheld_child_requirement
             FROM work_task_sync_evidence_feed_members
             WHERE project_id=?1 AND origin_id=?2 AND feed=?3 AND position<=?4
             ORDER BY position",
        )?;
        let rows = statement.query_map(
            params![
                self.project.0,
                self.request.origin.as_str(),
                serde_json::to_string(feed)?,
                through
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )?;
        let mut previous = 0;
        for row in rows {
            let (position, id, kind, withheld_reason, row_work_id, row_parent_id, row_child_req) =
                row?;
            if position != previous + 1 {
                return Ok(false);
            }
            if withheld_reason.is_some() {
                let skip = match withheld {
                    WithheldHandling::Refuse => false,
                    WithheldHandling::SkipNonSourceObservations => {
                        let id = super::stored_id(id)?;
                        kind != "execution_observation"
                            && kind != "unadmitted_execution_observation"
                            && self.verified_withheld_bytes(&id, &kind).is_some()
                    }
                    WithheldHandling::SkipUnrelatedWork(target) => {
                        let id = super::stored_id(id)?;
                        match self.verified_withheld_bytes(&id, &kind) {
                            None => false,
                            Some(bytes) if kind == "work_event" => {
                                let Some(work_id) = row_work_id
                                    .as_deref()
                                    .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
                                    .map(crate::WorkId)
                                else {
                                    return Ok(false);
                                };
                                let parent_id = match row_parent_id.as_deref() {
                                    Some(raw) => match uuid::Uuid::parse_str(raw) {
                                        Ok(id) => Some(crate::WorkId(id)),
                                        Err(_) => return Ok(false),
                                    },
                                    None => None,
                                };
                                let Some(child_requirement) =
                                    row_child_req.as_deref().and_then(|raw| {
                                        super::witnesses::parse_child_requirement(raw).ok()
                                    })
                                else {
                                    return Ok(false);
                                };
                                let event: crate::WorkEvent = serde_json::from_slice(&bytes)?;
                                self.event_matches_feed(feed, &event)
                                    && event.work_id == work_id
                                    && event.work.parent_id == parent_id
                                    && event.work.child_requirement == child_requirement
                                    && event.work_id != target
                            }
                            Some(_) => true,
                        }
                    }
                };
                if !skip {
                    return Ok(false);
                }
                previous = position;
                continue;
            }
            let id = super::stored_id(id)?;
            self.bytes(&id, &kind)?;
            visit(position, &id, &kind)?;
            previous = position;
        }
        Ok(previous == through)
    }

    fn governing(
        &self,
        evaluation: &ObjectId,
        record: &AcceptanceEvaluation,
        witness: &ObjectId,
    ) -> Result<Option<WorkItem>> {
        let witness: GoverningSnapshotWitness =
            self.load(witness, "evidence_governing_snapshot")?;
        let expected = GoverningBasis {
            evaluation: evaluation.clone(),
            project_id: record.project_id.clone(),
            work_id: record.work_id,
            work_revision: record.work_revision,
            content_fingerprint: record.work_revision_hash.clone(),
        };
        Ok(witness.validate(&expected)?.cloned())
    }
}

/// The full independently retained governing object is compared canonically.
fn same_governing(original: &WorkItem, destination: &WorkItem) -> Result<bool> {
    // Revision numbers and local run generations are host-local, not proof of
    // equality. The independently identified original is validated before this.
    let mut destination = destination.clone();
    destination.revision = original.revision;
    destination.active_run_id = original.active_run_id;
    destination.lifecycle = original.lifecycle;
    destination.updated_at = original.updated_at;
    destination.restored = original.restored;
    // A restored task has local creation attribution. It does not change the
    // governing criteria, bindings or policy selected for this use.
    destination.created_by.clone_from(&original.created_by);
    destination.created_at = original.created_at;
    Ok(
        CanonicalObject::freeze(original)?.bytes()
            == CanonicalObject::freeze(&destination)?.bytes(),
    )
}

fn inspect(
    history: &History<'_>,
    destination: &super::verification::applicability::Destination,
    policy: &AcceptanceEvaluationPolicy,
    source: &crate::source::SourceId,
) -> Result<Option<Refusal>> {
    if history.depth > 1_024 {
        return Ok(Some(Refusal::IncompleteClosure));
    }
    match &history.request.proof {
        HistoricalProof::Evaluation {
            evaluation,
            governing_witness,
        } => evaluation::inspect(
            history,
            destination,
            policy,
            source,
            evaluation,
            governing_witness,
            None,
        ),
        HistoricalProof::NativeCompletion {
            seal,
            governing_witness,
        } => seal::inspect(
            history,
            destination,
            policy,
            source,
            seal,
            governing_witness.as_ref(),
        ),
    }
}

//! Qualified historical feed context. These tables never feed native execution.

use super::{
    Connection, EvidenceError, EvidencePack, ObjectId, OptionalExtension, PersistenceError,
    ProjectId, RecordEnvelope, RecordKind, Result, StoreError, invalid, object_on, params,
    stored_id,
};
use crate::task_sync::evidence::witnesses::{
    FeedBoundary, FeedMember, GoverningBasis, GoverningSnapshotWitness, OriginFeed, OriginFeedCut,
    OriginFeedSegment, WitnessProblem,
};
use std::collections::BTreeMap;

pub(super) fn create_schema(connection: &Connection) -> std::result::Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_evidence_witnesses (
             object_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             object_kind TEXT NOT NULL,
             project_id TEXT NOT NULL,
             origin_id TEXT NOT NULL REFERENCES objects(object_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_evidence_feed_members (
             project_id TEXT NOT NULL,
             origin_id TEXT NOT NULL REFERENCES objects(object_id),
             feed TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position>0),
             object_kind TEXT NOT NULL,
             object_id TEXT NOT NULL,
             segment_id TEXT NOT NULL REFERENCES objects(object_id),
             work_id TEXT,
             run_id TEXT,
             withheld_reason TEXT,
             withheld_parent_id TEXT,
             withheld_child_requirement TEXT,
             PRIMARY KEY(project_id,origin_id,feed,position)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_task_sync_feed_event_position
             ON work_task_sync_evidence_feed_members(project_id,origin_id,feed,object_id,position)
             WHERE object_kind='work_event';
         CREATE INDEX IF NOT EXISTS work_task_sync_feed_run_position
             ON work_task_sync_evidence_feed_members(project_id,origin_id,feed,work_id,run_id,position)
             WHERE object_kind='work_event';
         CREATE INDEX IF NOT EXISTS work_task_sync_feed_withheld_object
             ON work_task_sync_evidence_feed_members(project_id, origin_id, object_id)
             WHERE withheld_reason IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_task_sync_feed_segment_position
             ON work_task_sync_evidence_feed_members(segment_id, position);",
    )?;
    Ok(())
}

pub(super) fn clear(connection: &Connection) -> Result<()> {
    connection.execute_batch("DELETE FROM work_task_sync_evidence_feed_members; DELETE FROM work_task_sync_evidence_witnesses;")?;
    Ok(())
}

fn problem(problem: WitnessProblem) -> PersistenceError {
    EvidenceError::Witness(problem).into()
}
fn feed_key(source: &OriginFeed) -> Result<String> {
    Ok(serde_json::to_string(&source.feed)?)
}

fn qualified_body(
    connection: &Connection,
    project: &ProjectId,
    origin: &ObjectId,
    id: &ObjectId,
    kind: RecordKind,
) -> Result<Vec<u8>> {
    let qualified: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_members member
         JOIN work_task_sync_evidence_packs pack ON pack.pack_id=member.pack_id
         WHERE pack.project_id=?1 AND member.origin_id=?2 AND member.object_id=?3 AND member.object_kind=?4)",
        params![project.0, origin.as_str(), id.as_str(), kind.as_str()],
        |row| row.get(0),
    )?;
    if !qualified {
        return Err(invalid(
            "witness dependency lacks its original qualified membership",
        ));
    }
    let (actual, bytes) =
        object_on(connection, id)?.ok_or_else(|| invalid("witness dependency is missing"))?;
    if actual != kind.as_str() {
        return Err(EvidenceError::RecordConflict(id.clone()).into());
    }
    Ok(bytes)
}

fn scope(source: &OriginFeed, project: &ProjectId, origin: &ObjectId) -> Result<()> {
    if source.project_id != *project || source.origin != *origin {
        return Err(problem(WitnessProblem::SourceScopeDiffers));
    }
    Ok(())
}

fn segment_on(
    connection: &Connection,
    source: &OriginFeed,
    id: &ObjectId,
) -> Result<OriginFeedSegment> {
    let body = qualified_body(
        connection,
        &source.project_id,
        &source.origin,
        id,
        RecordKind::OriginFeedSegment,
    )?;
    let segment: OriginFeedSegment = serde_json::from_slice(&body)?;
    if segment.source != *source {
        return Err(problem(WitnessProblem::SourceScopeDiffers));
    }
    let indexed: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_witnesses WHERE object_id=?1 AND object_kind=?2 AND project_id=?3 AND origin_id=?4)",params![id.as_str(),RecordKind::OriginFeedSegment.as_str(),source.project_id.0,source.origin.as_str()],|row| row.get(0))?;
    if !indexed {
        return Err(problem(WitnessProblem::CutUnavailable));
    }
    Ok(segment)
}

fn previous(connection: &Connection, segment: &OriginFeedSegment) -> Result<FeedBoundary> {
    match &segment.predecessor {
        None => Ok(FeedBoundary {
            source: segment.source.clone(),
            through: 0,
            segment: None,
            endpoint: None,
        }),
        Some(id) => {
            let prior = segment_on(connection, &segment.source, id)?;
            Ok(FeedBoundary {
                source: prior.source,
                through: prior.through,
                segment: Some(id.clone()),
                endpoint: prior.entries.last().cloned(),
            })
        }
    }
}

fn child_requirement_str(requirement: crate::ChildRequirement) -> &'static str {
    match requirement {
        crate::ChildRequirement::Required => "required",
        crate::ChildRequirement::Optional => "optional",
    }
}

pub(super) fn parse_child_requirement(raw: &str) -> Result<crate::ChildRequirement> {
    match raw {
        "required" => Ok(crate::ChildRequirement::Required),
        "optional" => Ok(crate::ChildRequirement::Optional),
        _ => Err(invalid(
            "stored withheld feed member child_requirement is invalid",
        )),
    }
}

struct StoredFeedMemberRow {
    object_kind: String,
    object_id: String,
    withheld_reason: Option<String>,
    work_id: Option<String>,
    parent_id: Option<String>,
    child_requirement: Option<String>,
}

fn known_member_row(
    connection: &Connection,
    source: &OriginFeed,
    position: i64,
) -> Result<Option<(FeedMember, Option<crate::WorkId>)>> {
    let found = connection
        .query_row(
            "SELECT object_kind,object_id,withheld_reason,work_id,withheld_parent_id,withheld_child_requirement
             FROM work_task_sync_evidence_feed_members
             WHERE project_id=?1 AND origin_id=?2 AND feed=?3 AND position=?4",
            params![source.project_id.0, source.origin.as_str(), feed_key(source)?, position],
            |row| {
                Ok(StoredFeedMemberRow {
                    object_kind: row.get(0)?,
                    object_id: row.get(1)?,
                    withheld_reason: row.get(2)?,
                    work_id: row.get(3)?,
                    parent_id: row.get(4)?,
                    child_requirement: row.get(5)?,
                })
            },
        )
        .optional()?;
    found
        .map(
            |StoredFeedMemberRow {
                 object_kind,
                 object_id: id,
                 withheld_reason: withheld,
                 work_id,
                 parent_id,
                 child_requirement: child_req,
             }| {
                let withheld_reason = withheld
                    .as_deref()
                    .map(|raw| {
                        crate::task_sync::evidence::witnesses::FeedMemberWithheldReason::from_stored(
                            raw,
                        )
                        .ok_or_else(|| invalid("stored withheld feed member reason is invalid"))
                    })
                    .transpose()?;
                let stored_work_id = work_id
                    .as_deref()
                    .map(|raw| {
                        uuid::Uuid::parse_str(raw)
                            .map(crate::WorkId)
                            .map_err(|_| invalid("stored feed member work id is invalid"))
                    })
                    .transpose()?;
                let withheld_work_id = if withheld_reason.is_some() && object_kind == "work_event" {
                    stored_work_id
                } else {
                    None
                };
                let withheld_parent_id = parent_id
                    .as_deref()
                    .map(|raw| {
                        uuid::Uuid::parse_str(raw)
                            .map(crate::WorkId)
                            .map_err(|_| invalid("stored withheld feed member parent id is invalid"))
                    })
                    .transpose()?;
                let withheld_child_requirement = child_req
                    .as_deref()
                    .map(parse_child_requirement)
                    .transpose()?;
                Ok((
                    FeedMember {
                        position,
                        object_kind,
                        object_id: stored_id(id)?,
                        withheld_reason,
                        withheld_work_id,
                        withheld_parent_id,
                        withheld_child_requirement,
                    },
                    stored_work_id,
                ))
            },
        )
        .transpose()
}

fn known_member(
    connection: &Connection,
    source: &OriginFeed,
    position: i64,
) -> Result<Option<FeedMember>> {
    Ok(known_member_row(connection, source, position)?.map(|(member, _)| member))
}

type WithheldTuple = (
    String,
    Option<crate::WorkId>,
    Option<crate::WorkId>,
    Option<crate::ChildRequirement>,
);

fn validate_segment(
    connection: &Connection,
    project: &ProjectId,
    record: &RecordEnvelope,
    writing: bool,
    seen_withheld: &mut BTreeMap<(ObjectId, ObjectId), WithheldTuple>,
) -> Result<()> {
    let segment: OriginFeedSegment = serde_json::from_slice(record.canonical_bytes())?;
    scope(&segment.source, project, record.origin())?;
    segment.validate(&previous(connection, &segment)?)?;
    for entry in &segment.entries {
        let kind = RecordKind::parse(&entry.object_kind)?;
        let (entry_work_id, entry_parent_id, entry_child_requirement) = if entry
            .withheld_reason
            .is_none()
        {
            let bytes =
                qualified_body(connection, project, record.origin(), &entry.object_id, kind)?;
            if kind == RecordKind::WorkEvent {
                let event: crate::WorkEvent = serde_json::from_slice(&bytes)?;
                (
                    Some(event.work_id),
                    event.work.parent_id,
                    Some(event.work.child_requirement),
                )
            } else {
                (None, None, None)
            }
        } else {
            let withheld_key = (record.origin().clone(), entry.object_id.clone());
            let tuple = (
                entry.object_kind.clone(),
                entry.withheld_work_id,
                entry.withheld_parent_id,
                entry.withheld_child_requirement,
            );
            if let Some(prev) = seen_withheld.get(&withheld_key) {
                if prev.0 != tuple.0 {
                    return Err(EvidenceError::RecordConflict(entry.object_id.clone()).into());
                }
                if prev != &tuple {
                    return Err(problem(WitnessProblem::SourceFeedConflict {
                        position: entry.position,
                    }));
                }
            } else {
                // Every retained withheld row for a given (project, origin, object_id)
                // shares one structural tuple, scoped strictly to that declaring
                // project and origin so an unverified withheld assertion from one
                // origin never constrains another project or origin.
                let existing = connection
                    .prepare_cached(
                        "SELECT object_kind, work_id, withheld_parent_id, withheld_child_requirement
                             FROM work_task_sync_evidence_feed_members
                             INDEXED BY work_task_sync_feed_withheld_object
                             WHERE project_id=?1 AND origin_id=?2 AND object_id=?3 AND withheld_reason IS NOT NULL
                             LIMIT 1",
                    )?
                    .query_row(
                        params![
                            project.0.as_str(),
                            record.origin().as_str(),
                            entry.object_id.as_str(),
                        ],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                            ))
                        },
                    )
                    .optional()?;
                if let Some((row_kind, row_work, row_parent, row_req)) = existing {
                    if row_kind != entry.object_kind {
                        return Err(EvidenceError::RecordConflict(entry.object_id.clone()).into());
                    }
                    let expected_work = entry.withheld_work_id.map(|id| id.0.to_string());
                    let expected_parent = entry.withheld_parent_id.map(|id| id.0.to_string());
                    let expected_req = entry.withheld_child_requirement.map(child_requirement_str);
                    if row_work != expected_work
                        || row_parent != expected_parent
                        || row_req.as_deref() != expected_req
                    {
                        return Err(problem(WitnessProblem::SourceFeedConflict {
                            position: entry.position,
                        }));
                    }
                }
                let scoped_canonical = connection
                    .prepare_cached(
                        "SELECT object.object_kind, object.canonical_json
                         FROM objects AS object
                         WHERE object.object_id = ?1
                           AND (NOT EXISTS(
                                    SELECT 1 FROM work_task_sync_evidence_imported AS imported
                                    WHERE imported.object_id = object.object_id
                                )
                                OR EXISTS(
                                    SELECT 1 FROM work_task_sync_evidence_members AS member
                                    JOIN work_task_sync_evidence_packs AS pack
                                      ON pack.pack_id = member.pack_id
                                    WHERE pack.project_id = ?2
                                      AND member.origin_id = ?3
                                      AND member.object_id = object.object_id
                                ))",
                    )?
                    .query_row(
                        params![
                            entry.object_id.as_str(),
                            project.0.as_str(),
                            record.origin().as_str(),
                        ],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
                    )
                    .optional()?;
                if let Some((actual_kind, bytes)) = scoped_canonical {
                    if actual_kind != kind.as_str() {
                        return Err(EvidenceError::RecordConflict(entry.object_id.clone()).into());
                    }
                    if kind == RecordKind::WorkEvent {
                        let event: crate::WorkEvent = serde_json::from_slice(&bytes)?;
                        if entry.withheld_work_id != Some(event.work_id)
                            || entry.withheld_parent_id != event.work.parent_id
                            || entry.withheld_child_requirement
                                != Some(event.work.child_requirement)
                        {
                            return Err(problem(WitnessProblem::SourceFeedConflict {
                                position: entry.position,
                            }));
                        }
                    }
                }
                seen_withheld.insert(withheld_key, tuple);
            }
            (
                entry.withheld_work_id,
                entry.withheld_parent_id,
                entry.withheld_child_requirement,
            )
        };
        match known_member_row(connection, &segment.source, entry.position)? {
            Some((known, known_work_id))
                if !known.same_identity(entry)
                    || (kind == RecordKind::WorkEvent
                        && (known_work_id != entry_work_id
                            || (known.withheld_reason.is_some()
                                && (known.withheld_parent_id != entry_parent_id
                                    || known.withheld_child_requirement
                                        != entry_child_requirement)))) =>
            {
                return Err(problem(WitnessProblem::SourceFeedConflict {
                    position: entry.position,
                }));
            }
            None if !writing => {
                return Err(problem(WitnessProblem::SourceFeedGap {
                    position: entry.position,
                }));
            }
            _ => {}
        }
        if writing {
            if let Some(reason) = entry.withheld_reason {
                let withheld_work_id = entry.withheld_work_id.map(|id| id.0.to_string());
                let withheld_parent_id = entry.withheld_parent_id.map(|id| id.0.to_string());
                let withheld_child_requirement =
                    entry.withheld_child_requirement.map(child_requirement_str);
                connection
                    .prepare_cached(
                        "INSERT INTO work_task_sync_evidence_feed_members
                            (project_id,origin_id,feed,position,object_kind,object_id,segment_id,work_id,run_id,withheld_reason,withheld_parent_id,withheld_child_requirement)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULL,?9,?10,?11)
                         ON CONFLICT(project_id,origin_id,feed,position) DO NOTHING",
                    )?
                    .execute(params![
                        project.0,
                        record.origin().as_str(),
                        feed_key(&segment.source)?,
                        entry.position,
                        entry.object_kind,
                        entry.object_id.as_str(),
                        record.object_id().as_str(),
                        withheld_work_id,
                        reason.as_str(),
                        withheld_parent_id,
                        withheld_child_requirement,
                    ])?;
            } else {
                connection
                    .prepare_cached(
                        "INSERT INTO work_task_sync_evidence_feed_members
                            (project_id,origin_id,feed,position,object_kind,object_id,segment_id,work_id,run_id,withheld_reason,withheld_parent_id,withheld_child_requirement)
                         SELECT ?1,?2,?3,?4,?5,?6,?7,
                            CASE WHEN ?5='work_event' THEN json_extract(canonical_json,'$.work_id') END,
                            CASE WHEN ?5='work_event' THEN json_extract(canonical_json,'$.run_id') END,
                            NULL,
                            NULL,
                            NULL
                         FROM objects WHERE object_id=?6
                         ON CONFLICT(project_id,origin_id,feed,position) DO UPDATE SET
                            segment_id=excluded.segment_id,
                            work_id=excluded.work_id,
                            run_id=excluded.run_id,
                            withheld_reason=NULL,
                            withheld_parent_id=NULL,
                            withheld_child_requirement=NULL
                         WHERE work_task_sync_evidence_feed_members.withheld_reason IS NOT NULL",
                    )?
                    .execute(params![
                        project.0,
                        record.origin().as_str(),
                        feed_key(&segment.source)?,
                        entry.position,
                        entry.object_kind,
                        entry.object_id.as_str(),
                        record.object_id().as_str()
                    ])?;
            }
        }
    }
    Ok(())
}

fn validate_cut(
    connection: &Connection,
    project: &ProjectId,
    record: &RecordEnvelope,
) -> Result<()> {
    let cut: OriginFeedCut = serde_json::from_slice(record.canonical_bytes())?;
    scope(&cut.source, project, record.origin())?;
    let mut segments = BTreeMap::new();
    for id in &cut.segments {
        segments.insert(id.clone(), segment_on(connection, &cut.source, id)?);
    }
    let prefix = if let Some(first) = cut.segments.first() {
        previous(connection, &segments[first])?
    } else {
        FeedBoundary {
            source: cut.source.clone(),
            through: 0,
            segment: None,
            endpoint: None,
        }
    };
    let mut known = BTreeMap::new();
    if let Some(endpoint) = &prefix.endpoint {
        let member = known_member(connection, &cut.source, endpoint.position)?
            .ok_or_else(|| problem(WitnessProblem::CutUnavailable))?;
        known.insert(member.position, member);
    }
    for segment in segments.values() {
        for entry in &segment.entries {
            let member =
                known_member(connection, &cut.source, entry.position)?.ok_or_else(|| {
                    problem(WitnessProblem::SourceFeedGap {
                        position: entry.position,
                    })
                })?;
            known.insert(member.position, member);
        }
    }
    cut.validate_chain(&prefix, &segments, &known)?;
    Ok(())
}

fn validate_governing(
    connection: &Connection,
    project: &ProjectId,
    record: &RecordEnvelope,
) -> Result<()> {
    let witness: GoverningSnapshotWitness = serde_json::from_slice(record.canonical_bytes())?;
    let bytes = qualified_body(
        connection,
        project,
        record.origin(),
        &witness.basis.evaluation,
        RecordKind::AcceptanceEvaluation,
    )?;
    let evaluation: crate::AcceptanceEvaluation = serde_json::from_slice(&bytes)?;
    let expected = GoverningBasis {
        evaluation: witness.basis.evaluation.clone(),
        project_id: evaluation.project_id,
        work_id: evaluation.work_id,
        work_revision: evaluation.work_revision,
        content_fingerprint: evaluation.work_revision_hash,
    };
    if expected.project_id != *project {
        return Err(problem(WitnessProblem::SourceScopeDiffers));
    }
    witness.validate(&expected)?;
    if let crate::task_sync::evidence::witnesses::SnapshotAvailability::Exact {
        source_snapshot: Some(id),
        ..
    } = &witness.snapshot
    {
        let bytes = qualified_body(
            connection,
            project,
            record.origin(),
            id,
            RecordKind::WorkSourceSnapshot,
        )?;
        let _: crate::WorkSourceSnapshot = serde_json::from_slice(&bytes)?;
    }
    Ok(())
}

fn is_witness(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::OriginFeedSegment
            | RecordKind::OriginFeedCut
            | RecordKind::GoverningSnapshotWitness
    )
}

pub(super) fn retain_records_on<'a>(
    connection: &Connection,
    project: &ProjectId,
    records: impl IntoIterator<Item = &'a RecordEnvelope>,
) -> Result<()> {
    let records = records.into_iter().collect::<Vec<_>>();
    // Reject any newly admitted record whose kind or WorkEvent structural keys
    // contradict a previously retained withheld feed member declared by the
    // SAME (project, origin), using the partial (project_id, origin_id, object_id)
    // index so an unverified withheld assertion from another project or origin
    // never blocks admission of a valid canonical record.
    for &record in &records {
        let existing = connection
            .prepare_cached(
                "SELECT position, object_kind, work_id, withheld_parent_id, withheld_child_requirement
                 FROM work_task_sync_evidence_feed_members
                 INDEXED BY work_task_sync_feed_withheld_object
                 WHERE project_id=?1 AND origin_id=?2 AND object_id=?3 AND withheld_reason IS NOT NULL
                 LIMIT 1",
            )?
            .query_row(
                params![
                    project.0.as_str(),
                    record.origin().as_str(),
                    record.object_id().as_str(),
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((position, row_kind, work_id, parent_id, child_req)) = existing else {
            continue;
        };
        let expected_kind = record.kind().as_str();
        if row_kind != expected_kind {
            return Err(EvidenceError::RecordConflict(record.object_id().clone()).into());
        }
        if record.kind() == RecordKind::WorkEvent {
            let event: crate::WorkEvent = serde_json::from_slice(record.canonical_bytes())?;
            let expected_work = event.work_id.0.to_string();
            let expected_parent = event.work.parent_id.map(|id| id.0.to_string());
            let expected_req = child_requirement_str(event.work.child_requirement);
            if work_id.as_deref() != Some(expected_work.as_str())
                || parent_id.as_deref() != expected_parent.as_deref()
                || child_req.as_deref() != Some(expected_req)
            {
                return Err(problem(WitnessProblem::SourceFeedConflict { position }));
            }
        }
    }
    // Segments may arrive in arbitrary pack order. Resolve only selected pending
    // links; retained prefixes are keyed and are never reloaded as full history.
    let mut pending = BTreeMap::new();
    for &record in records
        .iter()
        .filter(|record| record.kind() == RecordKind::OriginFeedSegment)
    {
        let segment: OriginFeedSegment = serde_json::from_slice(record.canonical_bytes())?;
        if let Some((prior, _)) = pending.insert(record.object_id().clone(), (record, segment))
            && prior.origin() != record.origin()
        {
            return Err(invalid("witness origin qualification differs"));
        }
    }
    let mut dependents: BTreeMap<ObjectId, Vec<ObjectId>> = BTreeMap::new();
    let mut ready = std::collections::VecDeque::new();
    for (id, (_, segment)) in &pending {
        if let Some(prior) = &segment.predecessor
            && pending.contains_key(prior)
        {
            dependents
                .entry(prior.clone())
                .or_default()
                .push(id.clone());
        } else {
            ready.push_back(id.clone());
        }
    }
    let mut seen_withheld = BTreeMap::new();
    while let Some(id) = ready.pop_front() {
        let (record, _) = pending
            .remove(&id)
            .ok_or_else(|| problem(WitnessProblem::ContinuityDiffers))?;
        validate_segment(connection, project, record, true, &mut seen_withheld)?;
        index(connection, project, record)?;
        if let Some(children) = dependents.remove(&id) {
            ready.extend(children);
        }
    }
    if !pending.is_empty() {
        return Err(problem(WitnessProblem::ContinuityDiffers));
    }
    for &record in records.iter().filter(|record| {
        is_witness(record.kind()) && record.kind() != RecordKind::OriginFeedSegment
    }) {
        match record.kind() {
            RecordKind::OriginFeedCut => validate_cut(connection, project, record)?,
            RecordKind::GoverningSnapshotWitness => {
                validate_governing(connection, project, record)?;
            }
            _ => unreachable!(),
        }
        index(connection, project, record)?;
    }
    Ok(())
}

/// Cold repair reads one original at a time. Valid segment predecessors always
/// have a smaller boundary; cuts and snapshots are checked after every segment.
pub(super) fn rebuild_on(connection: &Connection) -> Result<()> {
    let mut statement = connection.prepare(
        "SELECT DISTINCT pack.project_id,member.origin_id,member.object_id,member.object_kind,original.canonical_json
         FROM work_task_sync_evidence_members member
         JOIN work_task_sync_evidence_packs pack ON pack.pack_id=member.pack_id
         JOIN objects original ON original.object_id=member.object_id
         WHERE member.object_kind IN ('evidence_origin_feed_segment','evidence_origin_feed_cut','evidence_governing_snapshot')
         ORDER BY CASE member.object_kind WHEN 'evidence_origin_feed_segment' THEN 0 ELSE 1 END,
         json_extract(original.canonical_json,'$.from_exclusive'),member.object_id",
    )?;
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Vec<u8>>(4)?,
        ))
    })? {
        let (project, origin, id, kind, bytes) = row?;
        let record =
            RecordEnvelope::from_canonical(stored_id(origin)?, stored_id(id)?, &kind, bytes)?;
        retain_records_on(connection, &ProjectId(project), [&record])?;
    }
    Ok(())
}

fn index(connection: &Connection, project: &ProjectId, record: &RecordEnvelope) -> Result<()> {
    let actual: Option<(String,String,String)> = connection.query_row("SELECT object_kind,project_id,origin_id FROM work_task_sync_evidence_witnesses WHERE object_id=?1",[record.object_id().as_str()],|row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
    let expected = (
        record.kind().as_str().to_owned(),
        project.0.clone(),
        record.origin().to_string(),
    );
    if let Some(actual) = actual {
        if actual != expected {
            return Err(invalid("witness origin qualification differs"));
        }
    } else {
        connection.execute("INSERT INTO work_task_sync_evidence_witnesses(object_id,object_kind,project_id,origin_id) VALUES (?1,?2,?3,?4)",params![record.object_id().as_str(),expected.0,expected.1,expected.2])?;
    }
    Ok(())
}

pub(super) fn verify_pack(connection: &Connection, pack: &EvidencePack) -> Result<()> {
    let mut seen_withheld = BTreeMap::new();
    for record in pack
        .records()
        .iter()
        .filter(|record| is_witness(record.kind()))
    {
        let actual: (String,String,String) = connection.query_row("SELECT object_kind,project_id,origin_id FROM work_task_sync_evidence_witnesses WHERE object_id=?1",[record.object_id().as_str()],|row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
        if actual
            != (
                record.kind().as_str().to_owned(),
                pack.project_id().0.clone(),
                record.origin().to_string(),
            )
        {
            return Err(invalid("witness projection differs"));
        }
        match record.kind() {
            RecordKind::OriginFeedSegment => {
                validate_segment(
                    connection,
                    pack.project_id(),
                    record,
                    false,
                    &mut seen_withheld,
                )?;
            }
            RecordKind::OriginFeedCut => validate_cut(connection, pack.project_id(), record)?,
            RecordKind::GoverningSnapshotWitness => {
                validate_governing(connection, pack.project_id(), record)?;
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static WITNESS_SEGMENT_ENTRY_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(super) const VERIFY_COUNTS_PROJECTED_MEMBERS_SQL: &str =
    "SELECT project_id, origin_id, feed, segment_id, position, object_id, object_kind,
            withheld_reason, work_id, withheld_parent_id, withheld_child_requirement
     FROM work_task_sync_evidence_feed_members
     INDEXED BY work_task_sync_feed_segment_position
     ORDER BY segment_id, position";

pub(super) const VERIFY_COUNTS_WITHHELD_TUPLES_SQL: &str =
    "SELECT project_id, origin_id, object_id, object_kind, work_id, withheld_parent_id, withheld_child_requirement
     FROM work_task_sync_evidence_feed_members
     INDEXED BY work_task_sync_feed_withheld_object
     WHERE withheld_reason IS NOT NULL
     ORDER BY project_id, origin_id, object_id";

pub(super) fn verify_counts(connection: &Connection) -> Result<()> {
    type WithheldTuple = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    type FeedMemberRow = (
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let orphan_witness: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_witnesses witness
         WHERE NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_members member
                          WHERE member.object_id=witness.object_id))",
        [],
        |row| row.get(0),
    )?;
    if orphan_witness {
        return Err(invalid(
            "evidence witness projection contains unrelated rows",
        ));
    }
    // Decode each canonical segment once and stream projected feed members in
    // indexed (segment_id, position) order with O(single segment) memory.
    let mut projected_stmt = connection.prepare(VERIFY_COUNTS_PROJECTED_MEMBERS_SQL)?;
    let projected_rows =
        projected_stmt.query_map([], |row| -> rusqlite::Result<FeedMemberRow> {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
            ))
        })?;
    let mut seg_stmt = connection
        .prepare_cached("SELECT object_kind, canonical_json FROM objects WHERE object_id=?1")?;
    let mut witness_stmt = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_task_sync_evidence_witnesses
             WHERE object_id=?1 AND project_id=?2 AND origin_id=?3
         )",
    )?;
    let mut current_segment_id: Option<String> = None;
    let mut current_source: Option<(String, String, String)> = None;
    let mut current_entries: std::collections::HashMap<i64, FeedMember> =
        std::collections::HashMap::new();
    for row in projected_rows {
        let (
            project_id,
            origin_id,
            feed,
            segment_id,
            position,
            object_id,
            object_kind,
            withheld_reason,
            work_id,
            withheld_parent_id,
            withheld_child_requirement,
        ) = row?;
        if current_segment_id.as_deref() != Some(segment_id.as_str()) {
            let Some((seg_kind, seg_bytes)): Option<(String, Vec<u8>)> = seg_stmt
                .query_row([segment_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?
            else {
                return Err(invalid(
                    "evidence witness projection contains unrelated rows",
                ));
            };
            if seg_kind != RecordKind::OriginFeedSegment.as_str() {
                return Err(invalid(
                    "evidence witness projection contains unrelated rows",
                ));
            }
            let Ok(segment) = serde_json::from_slice::<OriginFeedSegment>(&seg_bytes) else {
                return Err(invalid(
                    "evidence witness projection contains unrelated rows",
                ));
            };
            let source_feed = feed_key(&segment.source)?;
            let witness_present: bool = witness_stmt.query_row(
                params![
                    segment_id.as_str(),
                    segment.source.project_id.0.as_str(),
                    segment.source.origin.as_str(),
                ],
                |row| row.get(0),
            )?;
            if !witness_present {
                return Err(invalid(
                    "evidence witness projection contains unrelated rows",
                ));
            }
            current_source = Some((
                segment.source.project_id.0,
                segment.source.origin.as_str().to_string(),
                source_feed,
            ));
            current_entries.clear();
            current_entries.reserve(segment.entries.len());
            for entry in segment.entries {
                #[cfg(test)]
                WITNESS_SEGMENT_ENTRY_VISITS.with(|c| c.set(c.get().saturating_add(1)));
                if current_entries.insert(entry.position, entry).is_some() {
                    return Err(invalid(
                        "evidence witness projection contains unrelated rows",
                    ));
                }
            }
            current_segment_id = Some(segment_id);
        }
        let Some((src_project, src_origin, src_feed)) = &current_source else {
            return Err(invalid(
                "evidence witness projection contains unrelated rows",
            ));
        };
        if project_id != *src_project || origin_id != *src_origin || feed != *src_feed {
            return Err(invalid(
                "evidence witness projection contains unrelated rows",
            ));
        }
        #[cfg(test)]
        WITNESS_SEGMENT_ENTRY_VISITS.with(|c| c.set(c.get().saturating_add(1)));
        let Some(entry) = current_entries.get(&position) else {
            return Err(invalid(
                "evidence witness projection contains unrelated rows",
            ));
        };
        let withheld_matches = if withheld_reason.is_none() {
            entry.withheld_reason.is_none()
        } else {
            entry
                .withheld_reason
                .map(crate::task_sync::evidence::witnesses::FeedMemberWithheldReason::as_str)
                == withheld_reason.as_deref()
                && entry.withheld_work_id.map(|w| w.0.to_string()).as_deref() == work_id.as_deref()
                && entry.withheld_parent_id.map(|w| w.0.to_string()).as_deref()
                    == withheld_parent_id.as_deref()
                && entry.withheld_child_requirement.map(child_requirement_str)
                    == withheld_child_requirement.as_deref()
        };
        if entry.object_id.as_str() != object_id
            || entry.object_kind != object_kind
            || !withheld_matches
        {
            return Err(invalid(
                "evidence witness projection contains unrelated rows",
            ));
        }
    }
    let different_event_keys: bool = connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM work_task_sync_evidence_feed_members member
            WHERE member.withheld_reason IS NOT NULL
              AND (member.run_id IS NOT NULL
                   OR (member.object_kind!='work_event'
                       AND (member.work_id IS NOT NULL
                            OR member.withheld_parent_id IS NOT NULL
                            OR member.withheld_child_requirement IS NOT NULL))
                   OR (member.object_kind='work_event'
                       AND (member.work_id IS NULL
                            OR member.withheld_child_requirement IS NULL
                            OR member.withheld_child_requirement NOT IN ('required','optional')))))
         OR EXISTS(
            SELECT 1 FROM work_task_sync_evidence_feed_members member
            WHERE member.withheld_reason IS NULL
              AND (member.withheld_parent_id IS NOT NULL
                   OR member.withheld_child_requirement IS NOT NULL
                   OR NOT EXISTS(SELECT 1 FROM objects original WHERE original.object_id=member.object_id)))
         OR EXISTS(
            SELECT 1 FROM work_task_sync_evidence_feed_members member
            JOIN objects original ON original.object_id=member.object_id
            WHERE member.withheld_reason IS NOT NULL
              AND (NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported imported
                              WHERE imported.object_id=member.object_id)
                   OR EXISTS(SELECT 1 FROM work_task_sync_evidence_members em
                             JOIN work_task_sync_evidence_packs ep ON ep.pack_id=em.pack_id
                             WHERE ep.project_id=member.project_id
                               AND em.origin_id=member.origin_id
                               AND em.object_id=member.object_id))
              AND (original.object_kind!=member.object_kind
                   OR (member.object_kind='work_event'
                       AND (member.work_id IS NOT json_extract(original.canonical_json,'$.work_id')
                            OR member.withheld_parent_id IS NOT json_extract(original.canonical_json,'$.work.parent_id')
                            OR member.withheld_child_requirement IS NOT json_extract(original.canonical_json,'$.work.child_requirement')))))
         OR EXISTS(
            SELECT 1 FROM work_task_sync_evidence_feed_members member
            JOIN objects original ON original.object_id=member.object_id
            WHERE member.withheld_reason IS NULL
              AND (original.object_kind!=member.object_kind
                   OR member.work_id IS NOT CASE WHEN member.object_kind='work_event'
                        THEN json_extract(original.canonical_json,'$.work_id') END
                   OR member.run_id IS NOT CASE WHEN member.object_kind='work_event'
                        THEN json_extract(original.canonical_json,'$.run_id') END))",
        [],
        |row| row.get(0),
    )?;
    if different_event_keys {
        return Err(invalid("evidence feed event stream keys differ"));
    }
    // Stream withheld rows in indexed (project_id, origin_id, object_id) order
    // (O(1) memory, zero SQLite temporary sort/group state) and verify every
    // withheld row declared by the same (project_id, origin_id) for the same
    // object_id agrees on its structural tuple.
    let mut withheld_stmt = connection.prepare(VERIFY_COUNTS_WITHHELD_TUPLES_SQL)?;
    let withheld_rows = withheld_stmt.query_map([], |row| -> rusqlite::Result<WithheldTuple> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
        ))
    })?;
    let mut previous_withheld: Option<WithheldTuple> = None;
    for row in withheld_rows {
        let current = row?;
        if let Some(prev) = &previous_withheld
            && prev.0 == current.0
            && prev.1 == current.1
            && prev.2 == current.2
            && (prev.3 != current.3
                || prev.4 != current.4
                || prev.5 != current.5
                || prev.6 != current.6)
        {
            return Err(invalid("evidence feed event stream keys differ"));
        }
        previous_withheld = Some(current);
    }
    // Entry equality alone does not qualify an extra row under another source.
    // Check once per segment/scope, rather than decoding it for every entry.
    let mut statement = connection.prepare(
        "SELECT DISTINCT project_id,origin_id,feed,segment_id
         FROM work_task_sync_evidence_feed_members",
    )?;
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })? {
        let (project, origin, feed, segment) = row?;
        let source = OriginFeed {
            project_id: ProjectId(project),
            origin: stored_id(origin)?,
            feed: serde_json::from_str(&feed)?,
        };
        let segment = segment_on(connection, &source, &stored_id(segment)?)?;
        if feed != feed_key(&segment.source)? {
            return Err(invalid("evidence feed projection source differs"));
        }
    }
    Ok(())
}

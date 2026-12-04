//! Refuse a whole immutable closure when its selected disclosure forbids prose.

use std::collections::BTreeMap;

use super::{Connection, RecordEnvelope, RecordKind, Result, invalid};
use crate::task_sync::{notes, progress::ExportProfile};
use crate::{ActorContext, Scope, WorkId, WorkItem};

mod content;

pub(super) fn validate<'a>(
    connection: &Connection,
    profile: &ExportProfile,
    records: impl Iterator<Item = &'a RecordEnvelope> + Clone,
    retained_labels: &BTreeMap<WorkId, Vec<String>>,
) -> Result<BTreeMap<WorkId, Vec<String>>> {
    let mut supersession = BTreeMap::new();
    validate_with_cache(
        connection,
        profile,
        records,
        retained_labels,
        &mut supersession,
    )
}

pub(super) fn validate_with_cache<'a>(
    connection: &Connection,
    profile: &ExportProfile,
    records: impl Iterator<Item = &'a RecordEnvelope> + Clone,
    retained_labels: &BTreeMap<WorkId, Vec<String>>,
    supersession: &mut BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
) -> Result<BTreeMap<WorkId, Vec<String>>> {
    profile
        .validate()
        .map_err(|_| invalid("native evidence disclosure profile is invalid"))?;
    // A foreign dependency may have no native task. Its original snapshots still
    // carry its labels; never install those snapshots as native state to check it.
    let mut labels = retained_labels.clone();
    for record in records.clone() {
        let item = match record.kind() {
            RecordKind::WorkEvent => {
                let event: crate::WorkEvent = serde_json::from_slice(record.canonical_bytes())?;
                if (event.run.is_some() || event.claim.is_some() || event.handoff_offer.is_some())
                    && (profile.origin_machine.is_none()
                        || notes::restricted(&event.work.labels)
                        || actor_excluded(&event.actor))
                {
                    return Err(invalid("native evidence activity disclosure refused"));
                }
                if event.run.is_some() || event.claim.is_some() || event.handoff_offer.is_some() {
                    require_work_disclosure(connection, event.work_id, true)?;
                }
                Some(event.work)
            }
            RecordKind::WorkItemRevision => Some(serde_json::from_slice::<WorkItem>(
                record.canonical_bytes(),
            )?),
            RecordKind::WorkRestoredRecord => {
                let restored: crate::graph_snapshot::RestoredRecord =
                    serde_json::from_slice(record.canonical_bytes())?;
                labels
                    .entry(restored.work_id)
                    .or_default()
                    .extend(restored.item.labels);
                None
            }
            _ => None,
        };
        if let Some(item) = item {
            labels.entry(item.work_id).or_default().extend(item.labels);
        }
    }
    for values in labels.values_mut() {
        values.sort();
        values.dedup();
    }
    // Pages can contain only a task revision, with no note or activity record
    // to trigger their checks. Retained closure labels also apply to every page.
    for (work, values) in &labels {
        if notes::restricted(values) {
            return Err(invalid("native evidence task disclosure refused"));
        }
        require_work_disclosure(connection, *work, true)?;
    }
    for record in records {
        validate_record(connection, profile, &labels, record, supersession)?;
    }
    Ok(labels)
}

fn validate_record(
    connection: &Connection,
    profile: &ExportProfile,
    labels: &BTreeMap<WorkId, Vec<String>>,
    record: &RecordEnvelope,
    supersession: &mut BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
) -> Result<()> {
    let native_remote_detail = record.kind() == RecordKind::RemoteVerificationAssociation
        && !super::super::is_imported_only(connection, record.object_id())?
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE object_id=?1 AND object_kind=?2 AND canonical_json=?3)",
            rusqlite::params![record.object_id().as_str(), record.kind().as_str(), record.canonical_bytes()],
            |row| row.get::<_, bool>(0),
        )?;
    content::validate(profile, record, native_remote_detail)?;
    let check = |work, body: &str, refs: &[String], actor: &ActorContext| {
        check_note(connection, profile, labels, work, body, refs, actor)
    };
    match record.kind() {
        RecordKind::MemoryVersion => {
            let memory: crate::MemoryVersion = serde_json::from_slice(record.canonical_bytes())?;
            let Scope::Work { work, .. } = memory.scope else {
                return Err(invalid(
                    "native evidence memory disclosure requires work scope",
                ));
            };
            check(work, &memory.body, &memory.refs, &memory.actor)?;
            if notes::restricted(&memory.tags)
                || matches!(
                    memory.sensitivity,
                    crate::Sensitivity::Restricted | crate::Sensitivity::SecretRef
                )
                || notes::prose_exclusion(&memory.title).is_some()
            {
                return Err(invalid("native evidence memory disclosure refused"));
            }
        }
        RecordKind::WorkEvidence => {
            let note: crate::WorkEvidence = serde_json::from_slice(record.canonical_bytes())?;
            refuse_superseded_completion(
                connection,
                note.work_id,
                record.object_id(),
                &note.summary,
                supersession,
            )?;
            check(note.work_id, &note.summary, &note.refs, &note.actor)?;
        }
        RecordKind::WorkObservation => {
            let note: crate::domain::WorkObservation =
                serde_json::from_slice(record.canonical_bytes())?;
            refuse_superseded_completion(
                connection,
                note.work_id,
                record.object_id(),
                &note.summary,
                supersession,
            )?;
            check(note.work_id, &note.summary, &note.refs, &note.actor)?;
        }
        RecordKind::WorkCheckpoint => {
            let note: crate::WorkCheckpoint = serde_json::from_slice(record.canonical_bytes())?;
            refuse_superseded_completion(
                connection,
                note.work_id,
                record.object_id(),
                &note.summary,
                supersession,
            )?;
            check(note.work_id, &note.summary, &[], &note.actor)?;
        }
        RecordKind::WorkRestoredEvidence => {
            let note: crate::RestoredWorkEvidence =
                serde_json::from_slice(record.canonical_bytes())?;
            refuse_superseded_completion(
                connection,
                note.work_id,
                record.object_id(),
                &note.summary,
                supersession,
            )?;
            check(note.work_id, &note.summary, &note.refs, &note.actor)?;
        }
        RecordKind::WorkRestoredRecord => {
            use super::super::super::shared::{
                RestoredMarkerSupersession, RestoredRecordProvenance,
            };
            let restored: crate::graph_snapshot::RestoredRecord =
                serde_json::from_slice(record.canonical_bytes())?;
            let info = disclosure_supersession(connection, restored.work_id, supersession)?;
            if info.restored_records.contains(record.object_id()) {
                return Err(invalid(
                    "evidence contains superseded completion text; omit this evidence from publication",
                ));
            }
            let provenance = RestoredRecordProvenance::build(&restored);
            if let Some(completion) = &restored.history.completion {
                match info.classify_restored_completion_supersession_in_restored_record(
                    record.object_id(),
                    &provenance,
                    completion,
                ) {
                    RestoredMarkerSupersession::Superseded => {
                        return Err(invalid(
                            "evidence contains superseded completion text; omit this evidence from publication",
                        ));
                    }
                    // `Unresolved` only occurs for ambiguous untagged peer completions where
                    // another live episode on this work still holds the exact summary; do not
                    // falsely reject a valid peer closure as superseded.
                    RestoredMarkerSupersession::NotSuperseded
                    | RestoredMarkerSupersession::Unresolved => {}
                }
            }
            for (event_idx, event) in restored.history.events.iter().enumerate() {
                match info.classify_restored_checkpoint_supersession_in_restored_record(
                    record.object_id(),
                    &restored,
                    &provenance,
                    event_idx,
                    event,
                ) {
                    RestoredMarkerSupersession::Superseded => {
                        return Err(invalid(
                            "evidence contains superseded completion text; omit this evidence from publication",
                        ));
                    }
                    RestoredMarkerSupersession::NotSuperseded
                    | RestoredMarkerSupersession::Unresolved => {}
                }
                if event.kind == "shared_completion_text"
                    && let Some(summary) = &event.reason
                {
                    match info.classify_restored_marker_supersession_in_restored_record(
                        record.object_id(),
                        &provenance,
                        event_idx,
                        &crate::WorkGraphSnapshotCompletion {
                            summary: summary.clone(),
                            completed_at: event.occurred_at,
                            actor: event.actor.clone(),
                            shared_text_revision: false,
                            completion_episode: event.completion_episode,
                        },
                    ) {
                        RestoredMarkerSupersession::Superseded => {
                            return Err(invalid(
                                "evidence contains superseded completion text; omit this evidence from publication",
                            ));
                        }
                        RestoredMarkerSupersession::NotSuperseded
                        | RestoredMarkerSupersession::Unresolved => {}
                    }
                }
            }
            for note in restored.history.notes {
                check(restored.work_id, &note.summary, &note.refs, &note.actor)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::storage::work::task_sync) fn check_restored_completion(
    connection: &Connection,
    work: WorkId,
    completion: &crate::WorkGraphSnapshotCompletion,
) -> Result<()> {
    if super::super::super::shared::work_disclosure_supersession(connection, work)?
        .is_restored_completion_superseded(completion)
    {
        return Err(invalid(
            "evidence contains superseded completion text; omit this evidence from publication",
        ));
    }
    Ok(())
}

fn disclosure_supersession<'a>(
    connection: &Connection,
    work: WorkId,
    cache: &'a mut BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
) -> Result<&'a super::super::super::shared::WorkDisclosureSupersession> {
    Ok(match cache.entry(work) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
            super::super::super::shared::work_disclosure_supersession(connection, work)?,
        ),
    })
}

fn is_superseded_completion_record(
    connection: &Connection,
    work: WorkId,
    id: &crate::ObjectId,
    text: &str,
    cache: &mut BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
) -> Result<bool> {
    let info = disclosure_supersession(connection, work, cache)?;
    Ok(info.native_records.get(id).is_some_and(|old| old == text))
}

fn refuse_superseded_completion(
    connection: &Connection,
    work: WorkId,
    id: &crate::ObjectId,
    text: &str,
    cache: &mut BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
) -> Result<()> {
    if is_superseded_completion_record(connection, work, id, text, cache)? {
        return Err(invalid(
            "evidence contains superseded completion text; omit this evidence from publication",
        ));
    }
    Ok(())
}

/// Operation-owned memoization and budget state shared across all feed entries
/// probed during one native evidence capture.
#[derive(Default)]
pub(super) struct ClosureProbeState {
    pub(super) supersession:
        BTreeMap<WorkId, super::super::super::shared::WorkDisclosureSupersession>,
    memo: BTreeMap<crate::ObjectId, bool>,
    visited_objects: usize,
    visited_bytes: usize,
    budget: crate::task_sync::evidence::limits::StagingBudget,
}

#[cfg(test)]
thread_local! {
    pub(crate) static CLOSURE_PROBE_OBJECT_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static CLOSURE_PROBE_MAX_OBJECTS_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn closure_probe_max_objects() -> usize {
    #[cfg(test)]
    if let Some(limit) = CLOSURE_PROBE_MAX_OBJECTS_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    crate::task_sync::evidence::limits::MAX_BATCH_OBJECTS
}

enum ProbeEnter {
    Done(bool),
    Push(ProbeFrame),
}

struct ProbeFrame {
    id: crate::ObjectId,
    deps: Vec<crate::ObjectId>,
    next_dep: usize,
    superseded: bool,
}

/// Read-only iterative, memoized, budget-bounded probe checking whether
/// transporting `root` (and its typed dependency closure) would include any
/// record carrying superseded completion prose. Propagates storage/decode
/// errors and returns a typed limit error if the probed closure exceeds the
/// batch object or byte budgets.
pub(super) fn closure_contains_superseded_completion(
    connection: &Connection,
    origin: &crate::ObjectId,
    root: &crate::ObjectId,
    state: &mut ClosureProbeState,
) -> Result<bool> {
    if let Some(&cached) = state.memo.get(root) {
        return Ok(cached);
    }
    let mut in_progress = std::collections::BTreeSet::new();
    let mut stack = Vec::new();
    match enter_probe_node(connection, origin, root, state, &mut in_progress)? {
        ProbeEnter::Done(value) => return Ok(value),
        ProbeEnter::Push(frame) => stack.push(frame),
    }
    while let Some(top) = stack.last_mut() {
        if top.superseded {
            let Some(finished) = stack.pop() else {
                return Err(invalid("disclosure probe stack underflow"));
            };
            in_progress.remove(&finished.id);
            state.memo.insert(finished.id, true);
            if let Some(parent) = stack.last_mut() {
                parent.superseded = true;
            } else {
                return Ok(true);
            }
            continue;
        }
        if top.next_dep < top.deps.len() {
            let dep = top.deps[top.next_dep].clone();
            top.next_dep += 1;
            if dep == *origin {
                continue;
            }
            if let Some(&cached) = state.memo.get(&dep) {
                if cached {
                    top.superseded = true;
                }
                continue;
            }
            if in_progress.contains(&dep) {
                continue;
            }
            match enter_probe_node(connection, origin, &dep, state, &mut in_progress)? {
                ProbeEnter::Done(true) => top.superseded = true,
                ProbeEnter::Done(false) => {}
                ProbeEnter::Push(child) => stack.push(child),
            }
        } else {
            let Some(finished) = stack.pop() else {
                return Err(invalid("disclosure probe stack underflow"));
            };
            in_progress.remove(&finished.id);
            state.memo.insert(finished.id, false);
            if stack.is_empty() {
                return Ok(false);
            }
        }
    }
    Ok(false)
}

fn enter_probe_node(
    connection: &Connection,
    origin: &crate::ObjectId,
    id: &crate::ObjectId,
    state: &mut ClosureProbeState,
    in_progress: &mut std::collections::BTreeSet<crate::ObjectId>,
) -> Result<ProbeEnter> {
    use crate::task_sync::evidence::limits;

    let Some((kind_str, bytes)) = super::object_on(connection, id)? else {
        state.memo.insert(id.clone(), false);
        return Ok(ProbeEnter::Done(false));
    };
    let Ok(kind) = RecordKind::parse(&kind_str) else {
        state.memo.insert(id.clone(), false);
        return Ok(ProbeEnter::Done(false));
    };
    state.visited_objects = state.visited_objects.saturating_add(1);
    limits::enforce(
        limits::LimitKind::BatchTooLarge,
        Some(id),
        limits::Dimension::Objects,
        state.visited_objects,
        closure_probe_max_objects(),
    )
    .map_err(crate::task_sync::evidence::EvidenceError::from)?;
    state.visited_bytes = state.visited_bytes.saturating_add(bytes.len());
    limits::enforce(
        limits::LimitKind::BatchTooLarge,
        Some(id),
        limits::Dimension::Bytes,
        state.visited_bytes,
        limits::MAX_BATCH_BYTES,
    )
    .map_err(crate::task_sync::evidence::EvidenceError::from)?;
    state
        .budget
        .reserve(bytes.len())
        .map_err(crate::task_sync::evidence::EvidenceError::from)?;

    #[cfg(test)]
    CLOSURE_PROBE_OBJECT_DECODES.with(|count| count.set(count.get() + 1));

    let self_superseded = match kind {
        RecordKind::WorkEvidence => {
            let note: crate::WorkEvidence = serde_json::from_slice(&bytes)?;
            is_superseded_completion_record(
                connection,
                note.work_id,
                id,
                &note.summary,
                &mut state.supersession,
            )?
        }
        RecordKind::WorkObservation => {
            let note: crate::domain::WorkObservation = serde_json::from_slice(&bytes)?;
            is_superseded_completion_record(
                connection,
                note.work_id,
                id,
                &note.summary,
                &mut state.supersession,
            )?
        }
        RecordKind::WorkCheckpoint => {
            let note: crate::WorkCheckpoint = serde_json::from_slice(&bytes)?;
            is_superseded_completion_record(
                connection,
                note.work_id,
                id,
                &note.summary,
                &mut state.supersession,
            )?
        }
        RecordKind::WorkRestoredEvidence => {
            let note: crate::RestoredWorkEvidence = serde_json::from_slice(&bytes)?;
            is_superseded_completion_record(
                connection,
                note.work_id,
                id,
                &note.summary,
                &mut state.supersession,
            )?
        }
        RecordKind::WorkRestoredRecord => {
            use super::super::super::shared::{
                RestoredMarkerSupersession, RestoredRecordProvenance,
            };
            let restored: crate::graph_snapshot::RestoredRecord = serde_json::from_slice(&bytes)?;
            let info =
                disclosure_supersession(connection, restored.work_id, &mut state.supersession)?;
            if info.restored_records.contains(id) {
                true
            } else {
                let mut hit = false;
                let provenance = RestoredRecordProvenance::build(&restored);
                if let Some(completion) = &restored.history.completion {
                    match info.classify_restored_completion_supersession_in_restored_record(
                        id,
                        &provenance,
                        completion,
                    ) {
                        RestoredMarkerSupersession::Superseded => hit = true,
                        // `Unresolved` only occurs for ambiguous untagged peer payloads where
                        // another live episode on this work still holds the exact summary; do
                        // not falsely withhold as superseded.
                        RestoredMarkerSupersession::NotSuperseded
                        | RestoredMarkerSupersession::Unresolved => {}
                    }
                }
                if !hit {
                    for (event_idx, event) in restored.history.events.iter().enumerate() {
                        match info.classify_restored_checkpoint_supersession_in_restored_record(
                            id,
                            &restored,
                            &provenance,
                            event_idx,
                            event,
                        ) {
                            RestoredMarkerSupersession::Superseded => {
                                hit = true;
                                break;
                            }
                            RestoredMarkerSupersession::NotSuperseded
                            | RestoredMarkerSupersession::Unresolved => {}
                        }
                        if event.kind == "shared_completion_text"
                            && let Some(summary) = &event.reason
                        {
                            match info.classify_restored_marker_supersession_in_restored_record(
                                id,
                                &provenance,
                                event_idx,
                                &crate::WorkGraphSnapshotCompletion {
                                    summary: summary.clone(),
                                    completed_at: event.occurred_at,
                                    actor: event.actor.clone(),
                                    shared_text_revision: false,
                                    completion_episode: event.completion_episode,
                                },
                            ) {
                                RestoredMarkerSupersession::Superseded => {
                                    hit = true;
                                    break;
                                }
                                RestoredMarkerSupersession::NotSuperseded
                                | RestoredMarkerSupersession::Unresolved => {}
                            }
                        }
                    }
                }
                hit
            }
        }
        _ => false,
    };
    if self_superseded {
        state.memo.insert(id.clone(), true);
        return Ok(ProbeEnter::Done(true));
    }
    let envelope =
        RecordEnvelope::from_canonical(origin.clone(), id.clone(), kind.as_str(), bytes)?;
    let deps: Vec<crate::ObjectId> =
        crate::task_sync::evidence::inventory::dependencies(&envelope)?
            .into_iter()
            .map(|dep| dep.object_id)
            .filter(|dep| dep != origin)
            .collect();
    if deps.is_empty() {
        state.memo.insert(id.clone(), false);
        return Ok(ProbeEnter::Done(false));
    }
    in_progress.insert(id.clone());
    Ok(ProbeEnter::Push(ProbeFrame {
        id: id.clone(),
        deps,
        next_dep: 0,
        superseded: false,
    }))
}

fn actor_excluded(actor: &ActorContext) -> bool {
    notes::author_exclusion(&actor.actor_id).is_some()
        || notes::author_exclusion(&actor.actor_kind).is_some()
}

fn check_note(
    connection: &Connection,
    profile: &ExportProfile,
    labels: &BTreeMap<WorkId, Vec<String>>,
    work: WorkId,
    body: &str,
    refs: &[String],
    actor: &ActorContext,
) -> Result<()> {
    if !profile.include_notes
        || !refs.is_empty()
        || notes::prose_exclusion(body).is_some()
        || actor_excluded(actor)
        || labels
            .get(&work)
            .is_some_and(|labels| notes::restricted(labels))
    {
        return Err(invalid("native evidence note disclosure refused"));
    }
    require_work_disclosure(connection, work, labels.contains_key(&work))
}

fn require_work_disclosure(
    connection: &Connection,
    work: WorkId,
    has_snapshot: bool,
) -> Result<()> {
    match crate::storage::work::query::load_work_item(connection, work) {
        Ok(item) if notes::restricted(&item.labels) => {
            Err(invalid("native evidence note disclosure refused"))
        }
        Ok(_) => Ok(()),
        Err(crate::storage::StoreError::WorkNotFound(_)) if has_snapshot => Ok(()),
        Err(error) => Err(error.into()),
    }
}

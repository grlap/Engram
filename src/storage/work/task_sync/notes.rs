//! Shared-note capture uses existing task-bound projections and primary-key origins.

use super::{
    Connection, ORIGIN_KIND, ObjectId, SharedActor, StoreError, TaskDocument, TaskSyncRefusal,
    TaskTree, WorkItem, invalid, origin,
};
use crate::task_sync::notes::{
    NoteOmissions, SharedDecision, SharedNote, SharedNoteKind, author_exclusion, prose_exclusion,
    restricted,
};
use rusqlite::OptionalExtension as _;

#[cfg(test)]
thread_local! {
    pub(crate) static NATIVE_NOTE_LOADS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(super) fn capture(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    include_native: bool,
    comparison: bool,
    omissions: &mut NoteOmissions,
) -> Result<(Vec<SharedNote>, bool), StoreError> {
    capture_inner(
        connection,
        item,
        machine,
        include_native,
        comparison,
        true,
        Some(omissions),
    )
}

/// Captures exportable notes for internal admission/recapture callers that
/// discard `NoteOmissions`. Uses the sparse rebuildable
/// `work_shareable_native_notes` (`withdrawn = 0`) projection instead of
/// enumerating excluded private notes, gates, withdrawn history, or run-feed
/// omission counters.
pub(super) fn capture_without_omissions(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    include_native: bool,
    comparison: bool,
) -> Result<(Vec<SharedNote>, bool), StoreError> {
    capture_inner(
        connection,
        item,
        machine,
        include_native,
        comparison,
        true,
        None,
    )
}

/// Intermediate pre-baseline note capture used by complete-folder apply for
/// admitted tasks whose disclosure can widen (un-restriction or completion
/// text change). Defers both completion supersession and retained-note alias
/// enforcement to the post-baseline publication export and postcondition, so
/// notes that remain superseded or are withdrawn by the admitted baseline do
/// not trigger false alias refusals.
pub(super) fn capture_candidates_without_supersession(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    include_native: bool,
    comparison: bool,
) -> Result<(Vec<SharedNote>, bool), StoreError> {
    capture_inner(
        connection,
        item,
        machine,
        include_native,
        comparison,
        false,
        None,
    )
}

fn capture_inner(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    include_native: bool,
    comparison: bool,
    apply_supersession: bool,
    mut omissions: Option<&mut NoteOmissions>,
) -> Result<(Vec<SharedNote>, bool), StoreError> {
    let origin = origin::for_item(connection, item)?;
    let included = origin.as_ref().is_some_and(|origin| origin.notes_included);
    let mut notes = Vec::new();
    let shared = super::shared::retained_for_capture(connection, item)?;
    let mut note_index = std::collections::HashMap::<ObjectId, usize>::new();
    let is_restricted = restricted(&item.labels);
    // Planning-only comparison still notices retained shared notes, but local
    // prose cannot change a repeat of a candidate that never included notes.
    if !include_native {
        if let Some(shared) = shared {
            let superseded =
                if comparison || is_restricted || !apply_supersession || shared.notes.is_empty() {
                    std::collections::BTreeMap::new()
                } else {
                    let candidate_ids: std::collections::BTreeSet<ObjectId> =
                        shared.notes.iter().map(|note| note.id.clone()).collect();
                    super::shared::native_superseded_completion_record_ids_for_candidates(
                        connection,
                        item,
                        &candidate_ids,
                    )?
                };
            for note in &shared.notes {
                if !comparison && is_restricted {
                    if let Some(omissions) = omissions.as_deref_mut() {
                        omissions.omit("restricted task");
                    }
                } else if !comparison && superseded.get(&note.id) == Some(&note.body) {
                    if let Some(omissions) = omissions.as_deref_mut() {
                        omissions.omit("superseded completion text");
                    }
                } else {
                    let idx = notes.len();
                    note_index.insert(note.id.clone(), idx);
                    notes.push(note.clone());
                }
            }
        }
        return Ok((notes, included));
    }
    // Inherited snapshot members lost their original note id. Import-owned
    // history is only a view of the shared members already read above.
    // Derive the legacy omission count in O(1) from durable `restored_note_total`
    // minus any keyed import-origin record contribution, without decoding every
    // note-bearing historical restored layer; doctor and repair retain canonical
    // per-layer consistency verification.
    if let Some(omissions) = omissions.as_deref_mut() {
        let durable_note_total =
            super::super::query::durable_episode_bounds(connection, item.work_id)?
                .map_or(0, |bounds| bounds.restored_note_total);
        if durable_note_total > 0 {
            let origin_note_count: i64 = if let Some(origin) = &origin {
                let mut stmt = connection.prepare_cached(
                    "SELECT note_count
                     FROM work_restored_records
                     WHERE work_id = ?1 AND record_id = ?2",
                )?;
                let count = stmt
                    .query_row(
                        rusqlite::params![item.work_id.0.to_string(), origin.record_id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                #[cfg(test)]
                super::super::cost::sql("restored_origin_note_count", &stmt);
                count
            } else {
                0
            };
            if origin_note_count < 0 || origin_note_count > durable_note_total {
                return Err(invalid(
                    "restored note count projection differs from durable restored note total",
                ));
            }
            let legacy_omitted = usize::try_from(durable_note_total - origin_note_count)
                .map_err(|_| invalid("restored note total exceeds local receipt capacity"))?;
            if legacy_omitted > 0 {
                omissions.omit_many("legacy note without original id", legacy_omitted);
            }
        }
    }
    let mut eligible_native = Vec::new();
    if !is_restricted {
        // Bounded read for both counted and omission-free capture: stream strictly
        // non-withdrawn statically-shareable native IDs from the rebuildable
        // projection and re-verify live snapshot policy on each candidate without
        // decoding private/excluded note bodies.
        super::super::sync_projections::visit_shareable_native_note_ids_for_item(
            connection,
            item.work_id,
            |id, family, kind| {
                #[cfg(test)]
                NATIVE_NOTE_LOADS.with(|count| count.set(count.get().saturating_add(1)));
                let note = super::super::notes::load_note(
                    connection,
                    item.work_id,
                    &id,
                    &family,
                    &kind,
                    false,
                )?;
                let excluded = match kind.as_str() {
                    "work_evidence" | "work_restored_evidence" if note.gate.is_some() => true,
                    "work_evidence" | "work_restored_evidence" | "work_observation" => {
                        !note.refs.is_empty()
                            || prose_exclusion(&note.summary).is_some()
                            || author_exclusion(&note.actor.actor_id).is_some()
                            || author_exclusion(&note.actor.actor_kind).is_some()
                    }
                    _ => return Err(invalid("unsupported native note kind")),
                };
                if !excluded {
                    eligible_native.push((id, note));
                }
                Ok(true)
            },
        )?;
    }
    if let Some(omissions) = omissions.as_deref_mut() {
        for (category, reason, count) in
            super::super::sync_projections::load_excluded_note_counts_for_item(
                connection,
                item.work_id,
            )?
        {
            if category == "fixed" || !is_restricted {
                omissions.omit_many(&reason, count);
            } else {
                omissions.omit_many("restricted task", count);
            }
        }
        if is_restricted {
            let shareable_count =
                super::super::sync_projections::count_non_withdrawn_shareable_native_notes_for_item(
                    connection,
                    item.work_id,
                )?;
            if shareable_count > 0 {
                omissions.omit_many("restricted task", shareable_count);
            }
        }
    }
    let superseded = if comparison || is_restricted || !apply_supersession {
        std::collections::BTreeMap::new()
    } else {
        let mut candidate_ids = std::collections::BTreeSet::new();
        if let Some(shared) = &shared {
            for note in &shared.notes {
                candidate_ids.insert(note.id.clone());
            }
        }
        for (id, _) in &eligible_native {
            candidate_ids.insert(id.clone());
        }
        if candidate_ids.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            super::shared::native_superseded_completion_record_ids_for_candidates(
                connection,
                item,
                &candidate_ids,
            )?
        }
    };
    if let Some(shared) = shared {
        for note in &shared.notes {
            if !comparison && is_restricted {
                if let Some(omissions) = omissions.as_deref_mut() {
                    omissions.omit("restricted task");
                }
            } else if !comparison && superseded.get(&note.id) == Some(&note.body) {
                if let Some(omissions) = omissions.as_deref_mut() {
                    omissions.omit("superseded completion text");
                }
            } else {
                let idx = notes.len();
                note_index.insert(note.id.clone(), idx);
                notes.push(note.clone());
            }
        }
    }
    for (id, note) in eligible_native {
        if !comparison && superseded.get(&id) == Some(&note.summary) {
            if let Some(omissions) = omissions.as_deref_mut() {
                omissions.omit("superseded completion text");
            }
            continue;
        }
        let retained = note_index.get(&id).map(|&idx| &notes[idx]);
        // A comparison capture publishes nothing, as for activity: a retained
        // note keeps its own alias there whatever alias the caller compares
        // under, and only a capture for publication refuses a changed one.
        if let Some(retained) = retained
            && !comparison
            && apply_supersession
            && machine.is_some_and(|machine| machine != retained.origin_machine)
        {
            return Err(TaskSyncRefusal::DivergentPlanning.invalid(
                "shared_identity: a retained native note cannot change its origin-machine alias",
            ));
        }
        let Some(machine) = retained
            .map(|note| note.origin_machine.as_str())
            .or(machine)
        else {
            continue;
        };
        let native = SharedNote {
            id,
            kind: if crate::domain::status_note_role(&note.actor).is_some() {
                SharedNoteKind::Status
            } else {
                SharedNoteKind::Generic
            },
            body: note.summary,
            author: SharedActor::from_actor(&note.actor),
            recorded_at: note.recorded_at,
            origin_machine: machine.into(),
        };
        if let Some(&idx) = note_index.get(&native.id) {
            if notes[idx] != native {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid("shared_identity: a retained native note differs or changes its origin-machine alias"));
            }
        } else {
            let idx = notes.len();
            note_index.insert(native.id.clone(), idx);
            notes.push(native);
        }
    }
    notes.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    Ok((notes, included))
}

pub(super) fn validate_native_echo(
    connection: &Connection,
    item: &WorkItem,
    incoming: &SharedNote,
) -> Result<(), StoreError> {
    if super::shared::foreign_original(connection, item, &incoming.id)? {
        let kind: String = connection.query_row(
            "SELECT object_kind FROM objects WHERE object_id=?1",
            [incoming.id.as_str()],
            |row| row.get(0),
        )?;
        let (work, body, author, recorded_at, excluded) = match kind.as_str() {
            "work_observation" => {
                let note: crate::domain::WorkObservation = super::evidence::shared_original_on(
                    connection,
                    &item.project_id,
                    &incoming.id,
                    &kind,
                )?;
                (
                    note.work_id,
                    note.summary,
                    note.actor,
                    note.created_at,
                    !note.refs.is_empty() || note.project_id != item.project_id,
                )
            }
            "work_evidence" => {
                let note: crate::WorkEvidence = super::evidence::shared_original_on(
                    connection,
                    &item.project_id,
                    &incoming.id,
                    &kind,
                )?;
                (
                    note.work_id,
                    note.summary,
                    note.actor,
                    note.created_at,
                    !note.refs.is_empty() || note.gate.is_some(),
                )
            }
            "work_restored_evidence" => {
                let note: crate::RestoredWorkEvidence = super::evidence::shared_original_on(
                    connection,
                    &item.project_id,
                    &incoming.id,
                    &kind,
                )?;
                (
                    note.work_id,
                    note.summary,
                    note.actor,
                    note.created_at,
                    !note.refs.is_empty() || note.gate.is_some(),
                )
            }
            _ => {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid("shared note id names a foreign original outside shared prose"));
            }
        };
        let expected = SharedNote {
            id: incoming.id.clone(),
            kind: if crate::domain::status_note_role(&author).is_some() {
                SharedNoteKind::Status
            } else {
                SharedNoteKind::Generic
            },
            body,
            author: SharedActor::from_actor(&author),
            recorded_at,
            origin_machine: incoming.origin_machine.clone(),
        };
        if work != item.work_id || excluded || expected != *incoming {
            return Err(TaskSyncRefusal::DivergentPlanning
                .invalid("shared_identity: note differs from its foreign canonical original"));
        }
        return Ok(());
    }
    let held: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE object_id=?1)",
        [incoming.id.as_str()],
        |row| row.get(0),
    )?;
    if !held {
        return Ok(());
    }
    let row = connection.prepare(&format!(
        "SELECT notes.family, object.object_kind FROM ({}) notes JOIN objects object ON object.object_id=notes.hash WHERE notes.hash=?2", super::super::notes::NOTE_OBJECTS
    ))?.query_map(rusqlite::params![item.work_id.0.to_string(), incoming.id.as_str()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    let Some((family, kind)) = row.first() else {
        return Err(
            TaskSyncRefusal::IdCollision.invalid("shared note id names a different native object")
        );
    };
    let note = super::super::notes::load_note(
        connection,
        item.work_id,
        &incoming.id,
        family,
        kind,
        false,
    )?;
    if note.gate.is_some()
        || note.verification.is_some()
        || !note.refs.is_empty()
        || !matches!(
            kind.as_str(),
            "work_evidence" | "work_restored_evidence" | "work_observation"
        )
    {
        return Err(TaskSyncRefusal::IdCollision
            .invalid("shared note id names a native object excluded from shared prose"));
    }
    let expected = SharedNote {
        id: incoming.id.clone(),
        kind: if crate::domain::status_note_role(&note.actor).is_some() {
            SharedNoteKind::Status
        } else {
            SharedNoteKind::Generic
        },
        body: note.summary,
        author: SharedActor::from_actor(&note.actor),
        recorded_at: note.recorded_at,
        origin_machine: incoming.origin_machine.clone(),
    };
    if expected != *incoming {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("shared_identity: incoming note differs from native canonical note"));
    }
    Ok(())
}

/// SQLite-only task-local capture of currently shareable ordinary notes for
/// decision authoring byte-budget checks when `notes_included` is enabled.
/// Reads only `retained_with_notes` and the task's non-verification native
/// note tables — never replaying `work_event` history or Git snapshots.
pub(in crate::storage::work) fn capture_for_budget(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    incoming_notes: Option<&[SharedNote]>,
    prospective_completion: Option<&crate::task_sync::SharedCompletion>,
) -> Result<Vec<SharedNote>, StoreError> {
    if restricted(&item.labels) {
        return Ok(Vec::new());
    }
    let mut notes = Vec::new();
    let mut note_index = std::collections::HashMap::<ObjectId, usize>::new();
    // Historical withdrawals are already partitioned out of
    // `work_shareable_native_notes(work_id, withdrawn = 0, note_id)`. Track
    // only notes newly withdrawn by this incoming update (bounded by the
    // single current baseline document's note list).
    let mut pending_withdrawn = std::collections::HashSet::<ObjectId>::new();
    if let Some(incoming) = incoming_notes {
        for note in incoming {
            let idx = notes.len();
            note_index.insert(note.id.clone(), idx);
            notes.push(note.clone());
        }
        // Any previously retained note absent from `incoming` will be recorded
        // as withdrawn upon admission and will not be re-emitted on export.
        if let Some(previous) = super::shared::retained_with_notes(connection, item, true)? {
            for note in previous.notes {
                if !note_index.contains_key(&note.id) {
                    pending_withdrawn.insert(note.id);
                }
            }
        }
    } else if let Some(shared) = super::shared::retained_with_notes(connection, item, true)? {
        for note in shared.notes {
            let idx = notes.len();
            note_index.insert(note.id.clone(), idx);
            notes.push(note);
        }
    }
    // Filter out completion notes superseded by an admitted or prospective
    // completion-text correction using a per-pass episode cache on the keyed
    // completion-supersession projection so each completion episode is read
    // and decoded at most once across both retained/incoming and native notes.
    let mut supersession_cache = super::shared::CompletionSupersessionCache::default();
    if !notes.is_empty() {
        let initial_ids: std::collections::BTreeSet<ObjectId> =
            notes.iter().map(|note| note.id.clone()).collect();
        let checked_superseded = supersession_cache.superseded_for_candidates(
            connection,
            item,
            &initial_ids,
            prospective_completion,
        )?;
        if !checked_superseded.is_empty() {
            notes.retain(|note| checked_superseded.get(&note.id) != Some(&note.body));
            note_index.clear();
            for (idx, note) in notes.iter().enumerate() {
                note_index.insert(note.id.clone(), idx);
            }
        }
    }
    let budget_limit =
        usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap_or(1024 * 1024);
    let note_lower_bound = |note: &SharedNote| -> usize {
        // Conservative lower bound of pretty-printed JSON size for one SharedNote.
        // Guaranteed <= actual serialized length so early stop never rejects a
        // task that still fits within `MAX_FILE_BYTES`.
        note.id
            .as_str()
            .len()
            .saturating_add(note.body.len())
            .saturating_add(note.origin_machine.len())
            .saturating_add(80)
    };
    let mut accumulated_bytes: usize = notes.iter().map(note_lower_bound).sum();
    if let Some(alias) = machine.filter(|_| accumulated_bytes <= budget_limit) {
        super::super::sync_projections::visit_shareable_native_note_ids_for_item(
            connection,
            item.work_id,
            |id, family, kind| {
                if pending_withdrawn.contains(&id) || note_index.contains_key(&id) {
                    return Ok(true);
                }
                if !matches!(
                    kind.as_str(),
                    "work_evidence" | "work_restored_evidence" | "work_observation"
                ) {
                    return Ok(true);
                }
                let note = super::super::notes::load_note(
                    connection,
                    item.work_id,
                    &id,
                    &family,
                    &kind,
                    false,
                )?;
                if note.gate.is_some()
                    || !note.refs.is_empty()
                    || prose_exclusion(&note.summary).is_some()
                    || author_exclusion(&note.actor.actor_id).is_some()
                    || author_exclusion(&note.actor.actor_kind).is_some()
                {
                    return Ok(true);
                }
                if supersession_cache.superseded_summary_for_member(
                    connection,
                    item,
                    &id,
                    prospective_completion,
                )? == Some(note.summary.as_str())
                {
                    return Ok(true);
                }
                let native = SharedNote {
                    id: id.clone(),
                    kind: if crate::domain::status_note_role(&note.actor).is_some() {
                        SharedNoteKind::Status
                    } else {
                        SharedNoteKind::Generic
                    },
                    body: note.summary,
                    author: SharedActor::from_actor(&note.actor),
                    recorded_at: note.recorded_at,
                    origin_machine: alias.into(),
                };
                accumulated_bytes = accumulated_bytes.saturating_add(note_lower_bound(&native));
                note_index.insert(id, notes.len());
                notes.push(native);
                Ok(accumulated_bytes <= budget_limit)
            },
        )?;
    }
    notes.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    Ok(notes)
}

/// Captures portable planning decisions for `item`, merging retained shared
/// decisions with native `work_planning_decision` objects even when broad
/// work-note export is off. Restricted tasks always omit decisions (including
/// in comparison captures). Never sets `notes_included`, never runs
/// `prose_exclusion`, and never triggers published-member Git snapshot reads.
pub(super) fn capture_decisions(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Vec<SharedDecision>, StoreError> {
    capture_decisions_for_item(connection, item, false)
}

pub(super) fn capture_decisions_for_item(
    connection: &Connection,
    item: &WorkItem,
    ignore_restricted: bool,
) -> Result<Vec<SharedDecision>, StoreError> {
    if !ignore_restricted && restricted(&item.labels) {
        return Ok(Vec::new());
    }
    let mut decisions = super::shared::retained_decisions(connection, item)?;
    let native = super::super::decision::native_decisions_for_item(
        connection,
        &item.project_id,
        item.work_id,
    )?;
    let mut native_shared = Vec::with_capacity(native.len());
    for (id, decision) in native {
        let author = SharedActor::from_actor(&decision.actor);
        crate::task_sync::validate_shared_actor(&author)?;
        if let Some(reason) =
            author_exclusion(&author.actor_id).or_else(|| author_exclusion(&author.actor_kind))
        {
            return Err(invalid(format!("shared decision refused: {reason}")));
        }
        native_shared.push(SharedDecision {
            id,
            body: decision.body,
            author,
            recorded_at: decision.created_at,
        });
    }
    super::shared::merge_decisions(&mut decisions, native_shared)?;
    Ok(decisions)
}

pub(super) fn validate_native_decision_echo(
    connection: &Connection,
    item: &WorkItem,
    incoming: &SharedDecision,
) -> Result<(), StoreError> {
    let stored: Option<(String, Vec<u8>)> = connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id = ?1",
            [incoming.id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((kind, bytes)) = stored else {
        return Ok(());
    };
    if kind != crate::domain::WORK_PLANNING_DECISION_KIND {
        return Err(TaskSyncRefusal::IdCollision
            .invalid("shared decision id names a different native canonical record"));
    }
    let decision: crate::domain::WorkPlanningDecision =
        crate::CanonicalObject::stored(&incoming.id, bytes)?.decode()?;
    if decision.project_id != item.project_id || decision.work_id != item.work_id {
        return Err(TaskSyncRefusal::IdCollision
            .invalid("shared decision id names a native decision on another task or project"));
    }
    let expected = SharedDecision {
        id: incoming.id.clone(),
        body: decision.body,
        author: SharedActor::from_actor(&decision.actor),
        recorded_at: decision.created_at,
    };
    if expected != *incoming {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("shared_identity: incoming decision differs from native canonical decision"));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static KNOWN_CHANGE_WITNESS_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Compare incoming shared notes and decisions against indexed origin witnesses
/// in O(incoming) keyed lookups; store-wide origin audits belong only to doctor
/// and graph saves.
pub(super) fn refuse_known_changes(
    connection: &Connection,
    tree: &TaskTree,
) -> Result<(), StoreError> {
    #[derive(Eq, PartialEq)]
    enum SharedMemberRef<'a> {
        Note(&'a SharedNote),
        Decision(&'a SharedDecision),
    }
    #[derive(Eq, PartialEq)]
    enum HeldMember {
        Note(SharedNote),
        Decision(SharedDecision),
    }
    let mut candidate = std::collections::BTreeMap::new();
    for task in &tree.tasks {
        for note in &task.notes {
            let local: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE object_id = ?1)",
                [note.id.as_str()],
                |row| row.get(0),
            )?;
            if local {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid("shared note id collides with a local canonical record"));
            }
            candidate.insert(&note.id, (task.id, SharedMemberRef::Note(note)));
        }
        for decision in &task.decisions {
            let local: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE object_id = ?1)",
                [decision.id.as_str()],
                |row| row.get(0),
            )?;
            if local {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid("shared decision id collides with a local canonical record"));
            }
            candidate.insert(&decision.id, (task.id, SharedMemberRef::Decision(decision)));
        }
    }
    if candidate.is_empty() {
        return Ok(());
    }
    let mut lookup = connection.prepare_cached(
        "SELECT member.record_id, member.project_id, member.work_id
         FROM work_task_sync_shared_identity_members AS identity
         JOIN work_task_sync_document_members AS member
           ON member.record_id = identity.record_id
          AND member.work_id = identity.work_id
         JOIN objects AS obj
           ON obj.object_id = member.record_id
         WHERE identity.family = 'note'
           AND identity.machine = ''
           AND identity.value = ?1
           AND obj.object_kind = ?2",
    )?;
    let mut doc_stmt = connection.prepare_cached(
        "SELECT document_json FROM work_task_sync_document_members
         WHERE record_id = ?1 AND work_id = ?2",
    )?;
    let mut cached_members: std::collections::HashMap<
        (String, String),
        std::collections::HashMap<ObjectId, HeldMember>,
    > = std::collections::HashMap::new();
    for (member_id, (task_id, incoming)) in candidate {
        let task_id_str = task_id.0.to_string();
        let witnesses = lookup
            .query_map(rusqlite::params![member_id.as_str(), ORIGIN_KIND], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (record_id, owner_project, owner_work) in witnesses {
            if owner_project != tree.project.project_id.0 || owner_work != task_id_str {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid("known shared note id differs from its task or shared fields"));
            }
            let cache_key = (record_id, owner_work);
            if !cached_members.contains_key(&cache_key) {
                #[cfg(test)]
                KNOWN_CHANGE_WITNESS_DECODES.with(|count| count.set(count.get().saturating_add(1)));
                let doc_bytes: Option<Vec<u8>> = doc_stmt.query_row(
                    rusqlite::params![cache_key.0.as_str(), cache_key.1.as_str()],
                    |row| row.get(0),
                )?;
                let bytes = doc_bytes.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "historical witness member is missing from projection".into(),
                    )
                })?;
                let held: TaskDocument = serde_json::from_slice(&bytes)?;
                let mut indexed = std::collections::HashMap::new();
                for note in held.notes {
                    indexed.insert(note.id.clone(), HeldMember::Note(note));
                }
                for decision in held.decisions {
                    indexed.insert(decision.id.clone(), HeldMember::Decision(decision));
                }
                cached_members.insert(cache_key.clone(), indexed);
            }
            let matches = match (cached_members[&cache_key].get(member_id), &incoming) {
                (Some(HeldMember::Note(held)), SharedMemberRef::Note(incoming)) => {
                    held == *incoming
                }
                (Some(HeldMember::Decision(held)), SharedMemberRef::Decision(incoming)) => {
                    held == *incoming
                }
                _ => false,
            };
            if !matches {
                return Err(TaskSyncRefusal::DivergentPlanning
                    .invalid("known shared note id differs from its task or shared fields"));
            }
        }
    }
    Ok(())
}

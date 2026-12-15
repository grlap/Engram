//! Shared-note capture uses existing task-bound projections and primary-key origins.

use super::{
    Connection, ORIGIN_KIND, ObjectId, RestoredRecord, SharedActor, SqliteStore, StoreError,
    TaskDocument, TaskSyncRefusal, TaskTree, WorkItem, invalid, origin,
};
use crate::task_sync::notes::{
    NoteOmissions, SharedNote, SharedNoteKind, author_exclusion, prose_exclusion, restricted,
};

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
        omissions,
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
    omissions: &mut NoteOmissions,
) -> Result<(Vec<SharedNote>, bool), StoreError> {
    capture_inner(
        connection,
        item,
        machine,
        include_native,
        comparison,
        false,
        omissions,
    )
}

fn capture_inner(
    connection: &Connection,
    item: &WorkItem,
    machine: Option<&str>,
    include_native: bool,
    comparison: bool,
    apply_supersession: bool,
    omissions: &mut NoteOmissions,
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
                    omissions.omit("restricted task");
                } else if !comparison && superseded.get(&note.id) == Some(&note.body) {
                    omissions.omit("superseded completion text");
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
    // Query only restored layers that actually carry legacy notes so note-free
    // completion correction layers stay O(1) to skip, and cross-check the sum
    // of canonical layer note counts against durable `restored_note_total` so a
    // damaged `note_count = 0` row fails closed instead of undercounting.
    let durable_note_total = super::super::query::durable_episode_bounds(connection, item.work_id)?
        .map_or(0, |bounds| bounds.restored_note_total);
    let records = connection
        .prepare_cached(
            "SELECT record_id, note_count
             FROM work_restored_records INDEXED BY work_restored_records_with_notes
             WHERE work_id = ?1 AND note_count > 0
             ORDER BY generation_index",
        )?
        .query_map([item.work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut observed_note_total = 0i64;
    for (raw_id, projected_note_count) in records {
        let is_origin = origin
            .as_ref()
            .is_some_and(|origin| origin.record_id.as_str() == raw_id);
        let id = ObjectId::from_stored(raw_id)
            .ok_or_else(|| invalid("invalid restored note record id"))?;
        let record: RestoredRecord =
            SqliteStore::get_typed_object_on(connection, &id, "work_restored_record")?
                .ok_or_else(|| invalid("restored note record missing"))?;
        if record.work_id != item.work_id
            || i64::try_from(record.history.notes.len()).ok() != Some(projected_note_count)
        {
            return Err(invalid(
                "restored note count projection differs from canonical restored record",
            ));
        }
        observed_note_total = observed_note_total
            .checked_add(projected_note_count)
            .ok_or_else(|| invalid("restored note total exceeds SQLite range"))?;
        if is_origin {
            continue;
        }
        for _ in record.history.notes {
            omissions.omit("legacy note without original id");
        }
    }
    if observed_note_total != durable_note_total {
        return Err(invalid(
            "restored note count projection differs from durable restored note total",
        ));
    }
    // The ordinary note allow-list cannot enumerate any host-private kind.
    let rows = connection
        .prepare(&format!(
            "SELECT notes.hash, notes.family, object.object_kind FROM ({}) notes
         JOIN objects object ON object.object_id = notes.hash ORDER BY notes.hash",
            super::super::notes::NOTE_OBJECTS,
        ))?
        .query_map([item.work_id.0.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let parsed_rows: Vec<(ObjectId, String, String)> = rows
        .into_iter()
        .map(|(id, family, kind)| {
            let id = ObjectId::from_stored(id).ok_or_else(|| invalid("invalid native note id"))?;
            Ok((id, family, kind))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let withdrawn = if parsed_rows.is_empty() {
        std::collections::BTreeSet::new()
    } else {
        super::shared::withdrawn_note_ids(connection, item)?
    };
    let mut eligible_native = Vec::new();
    for (id, family, kind) in parsed_rows {
        let note =
            super::super::notes::load_note(connection, item.work_id, &id, &family, &kind, false)?;
        if withdrawn.contains(&id) {
            continue;
        }
        let excluded = match kind.as_str() {
            "verification_evidence" | crate::domain::REMOTE_VERIFICATION_ASSOCIATION_KIND => {
                Some("host verification")
            }
            "environment_evidence" => Some("environment"),
            "work_evidence" | "work_restored_evidence" if note.gate.is_some() => Some("gate"),
            "work_evidence" | "work_restored_evidence" | "work_observation" => None,
            _ => return Err(invalid("unsupported native note kind")),
        }
        .or_else(|| restricted(&item.labels).then_some("restricted task"))
        .or_else(|| (!note.refs.is_empty()).then_some("references"))
        .or_else(|| prose_exclusion(&note.summary))
        .or_else(|| author_exclusion(&note.actor.actor_id))
        .or_else(|| author_exclusion(&note.actor.actor_kind));
        if let Some(reason) = excluded {
            omissions.omit(reason);
            continue;
        }
        eligible_native.push((id, note));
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
                omissions.omit("restricted task");
            } else if !comparison && superseded.get(&note.id) == Some(&note.body) {
                omissions.omit("superseded completion text");
            } else {
                let idx = notes.len();
                note_index.insert(note.id.clone(), idx);
                notes.push(note.clone());
            }
        }
    }
    for (id, note) in eligible_native {
        if !comparison && superseded.get(&id) == Some(&note.summary) {
            omissions.omit("superseded completion text");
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
    // These stored families belong to execution history, never note candidates.
    // These entries deliberately have no feed-row work_id; their run binds
    // them to the task. Read the indexed run feeds, counting each record once.
    let rows = connection
        .prepare(
            "SELECT entry.object_kind, count(DISTINCT entry.object_id)
         FROM work_runs run JOIN work_feed_entries entry
           ON entry.feed_kind = 'run_execution' AND entry.feed_id = run.run_id
         WHERE run.work_id = ?1 AND entry.object_kind IN ('acceptance_evaluation',
             'execution_observation', 'unadmitted_execution_observation', 'named_root_binding')
         GROUP BY entry.object_kind",
        )?
        .query_map([item.work_id.0.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (kind, count) in rows {
        let reason = match kind.as_str() {
            "acceptance_evaluation" => "evaluation",
            "named_root_binding" => "path binding",
            _ => "execution observation",
        };
        let count = usize::try_from(count)
            .map_err(|_| invalid("excluded-note count exceeds local receipt capacity"))?;
        *omissions.counts.entry(reason.into()).or_default() += count;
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

#[cfg(test)]
thread_local! {
    pub(crate) static KNOWN_CHANGE_WITNESS_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Compare incoming shared notes against indexed origin witnesses in O(incoming)
/// keyed lookups; store-wide origin audits belong only to doctor and graph saves.
pub(super) fn refuse_known_changes(
    connection: &Connection,
    tree: &TaskTree,
) -> Result<(), StoreError> {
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
            candidate.insert(&note.id, (task.id, note));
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
    let mut cached_notes: std::collections::HashMap<
        (String, String),
        std::collections::HashMap<ObjectId, SharedNote>,
    > = std::collections::HashMap::new();
    for (note_id, (task_id, incoming)) in candidate {
        let task_id_str = task_id.0.to_string();
        let witnesses = lookup
            .query_map(rusqlite::params![note_id.as_str(), ORIGIN_KIND], |row| {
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
            if !cached_notes.contains_key(&cache_key) {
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
                let indexed = held
                    .notes
                    .into_iter()
                    .map(|note| (note.id.clone(), note))
                    .collect();
                cached_notes.insert(cache_key.clone(), indexed);
            }
            if cached_notes[&cache_key].get(note_id) != Some(incoming) {
                return Err(TaskSyncRefusal::DivergentPlanning
                    .invalid("known shared note id differs from its task or shared fields"));
            }
        }
    }
    Ok(())
}

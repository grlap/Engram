//! Shared-note capture uses existing task-bound projections and primary-key origins.

use super::{
    Connection, ImportOrigin, ORIGIN_KIND, ObjectId, RestoredRecord, SharedActor, SqliteStore,
    StoreError, TaskSyncRefusal, TaskTree, WorkItem, invalid, origin,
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
    let mut current_shared_note_ids = std::collections::BTreeSet::new();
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
                current_shared_note_ids.insert(note.id.clone());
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
            SqliteStore::get_canonical_object_on(connection, &id, "work_restored_record")?
                .ok_or_else(|| invalid("restored note record missing"))?
                .decode()?;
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
    if let Some(shared) = &shared {
        for note in &shared.notes {
            current_shared_note_ids.insert(note.id.clone());
        }
    }
    let withdrawn = if parsed_rows.is_empty() {
        std::collections::BTreeSet::new()
    } else {
        super::shared::withdrawn_note_ids(connection, item)?
    };
    let origin_note_ids: std::collections::BTreeSet<ObjectId> =
        origin.as_ref().map_or_default(|origin| {
            origin
                .task
                .notes
                .iter()
                .map(|note| note.id.clone())
                .collect()
        });
    let mut eligible_native = Vec::new();
    for (id, family, kind) in parsed_rows {
        let note =
            super::super::notes::load_note(connection, item.work_id, &id, &family, &kind, false)?;
        super::shared::verify_note_withdrawal(
            connection,
            item,
            &id,
            &current_shared_note_ids,
            &withdrawn,
            &origin_note_ids,
        )?;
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
                )?
                .decode()?;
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
                )?
                .decode()?;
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
                )?
                .decode()?;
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

/// Audit-time comparison is store-wide; ordinary reads never enumerate origins.
pub(super) fn refuse_known_changes(
    connection: &Connection,
    tree: &TaskTree,
) -> Result<(), StoreError> {
    let mut candidate = std::collections::HashMap::new();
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
    let ids = connection
        .prepare("SELECT object_id FROM objects WHERE object_kind = ?1")?
        .query_map([ORIGIN_KIND], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let id = ObjectId::from_stored(id)
            .ok_or_else(|| TaskSyncRefusal::OriginMismatch.invalid(origin::ORIGIN_ID_INVALID))?;
        let origin: ImportOrigin =
            SqliteStore::get_canonical_object_on(connection, &id, ORIGIN_KIND)?
                .ok_or_else(|| TaskSyncRefusal::OriginMismatch.invalid(origin::ORIGIN_MISSING))?
                .decode()?;
        for note in &origin.task.notes {
            if let Some((task, incoming)) = candidate.get(&note.id)
                && (origin.project_id != tree.project.project_id
                    || *task != origin.task.id
                    || *incoming != note)
            {
                // A known id owned by another task or project collides; one
                // with the same owner but other shared fields diverges.
                let refusal =
                    if origin.project_id != tree.project.project_id || *task != origin.task.id {
                        TaskSyncRefusal::IdCollision
                    } else {
                        TaskSyncRefusal::DivergentPlanning
                    };
                return Err(
                    refusal.invalid("known shared note id differs from its task or shared fields")
                );
            }
        }
    }
    Ok(())
}

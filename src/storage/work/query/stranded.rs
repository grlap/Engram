//! Read-time navigation for children left below completed work.

use super::{
    Connection, OptionalExtension, SessionId, SqliteStore, StoreError, WorkEvent, WorkItem,
    WorkLifecycle, load_typed_work_object, load_work_item, params, parse_work_id,
};
use crate::{ObjectId, ProjectId, RestoredRecord};

#[cfg(test)]
mod tests;

pub(crate) struct StrandedChildren {
    pub items: Vec<(WorkItem, WorkItem)>,
    pub omitted: usize,
}

// Start from indexed Open children, never accumulated Completed history.
// Siblings are grouped so one canonical attribution probe serves each parent.
const CANDIDATES: &str = "
    SELECT child.work_id, parent.work_id
    FROM work_items child INDEXED BY work_items_ready
    CROSS JOIN work_items parent ON parent.work_id = child.parent_id
    WHERE child.project_id = ?1 AND child.lifecycle = 'open'
      AND parent.project_id = ?1 AND parent.lifecycle = 'completed'
    ORDER BY parent.work_id, child.work_id
";

macro_rules! actor_session_object_kinds {
    () => {
        "'work_event', 'work_evidence', 'verification_evidence', \
         'environment_evidence', 'imported_evidence_consumption', \
         'work_restored_evidence', 'work_observation'"
    };
}

macro_rules! actor_session_work_id_expr {
    () => {
        "replace(\
             replace(\
                 replace(\
                     replace(\
                         lower(\
                             CASE WHEN json_valid(object.canonical_json) THEN \
                                 CASE \
                                     WHEN object.object_kind IN ('verification_evidence', 'environment_evidence') \
                                          THEN json_extract(object.canonical_json, '$.binding.work_id') \
                                     WHEN object.object_kind = 'imported_evidence_consumption' \
                                          THEN json_extract(object.canonical_json, '$.request.binding.work_id') \
                                     ELSE json_extract(object.canonical_json, '$.work_id') \
                                 END \
                             END\
                         ), \
                         'urn:uuid:', ''\
                     ), \
                     '{', ''\
                 ), \
                 '}', ''\
             ), \
             '-', ''\
         )"
    };
}

macro_rules! actor_session_id_expr {
    () => {
        "CASE WHEN json_valid(object.canonical_json) \
              THEN json_extract(object.canonical_json, '$.actor.session_id') END"
    };
}

macro_rules! actor_session_text_guard {
    () => {
        "CASE WHEN json_valid(object.canonical_json) \
              THEN json_type(object.canonical_json, '$.actor.session_id') END = 'text'"
    };
}

macro_rules! note_anchor_sql {
    ($table:literal, $id:literal, $kind_filter:literal) => {
        concat!(
            "SELECT object.object_id, object.object_kind, NULL
             FROM objects object INDEXED BY objects_work_actor_session
             CROSS JOIN ",
            $table,
            " note ON note.",
            $id,
            " = object.object_id
             WHERE object.object_kind IN (",
            actor_session_object_kinds!(),
            ")
               AND ",
            actor_session_text_guard!(),
            "
               AND ",
            actor_session_work_id_expr!(),
            " = ?4
               AND ",
            actor_session_id_expr!(),
            " = ?3
               AND ",
            $kind_filter,
            "
               AND note.work_id = ?1
             LIMIT 1"
        )
    };
}

const EVENT_ANCHOR: &str = concat!(
    "SELECT object.object_id, object.object_kind, NULL
     FROM objects object INDEXED BY objects_work_actor_session
     CROSS JOIN work_feed_entries entry
         ON entry.feed_kind = 'project'
        AND entry.feed_id = ?2
        AND entry.object_id = object.object_id
     WHERE object.object_kind IN (",
    actor_session_object_kinds!(),
    ")
       AND ",
    actor_session_text_guard!(),
    "
       AND ",
    actor_session_work_id_expr!(),
    " = ?4
       AND ",
    actor_session_id_expr!(),
    " = ?3
       AND object.object_kind = 'work_event'
       AND entry.work_id = ?1 AND entry.work_id IS NOT NULL
       AND entry.object_kind = 'work_event'
     LIMIT 1"
);

const RUN_ANCHOR: &str = note_anchor_sql!(
    "work_run_evidence",
    "evidence_id",
    "object.object_kind IN ('work_evidence', 'verification_evidence', 'environment_evidence', 'imported_evidence_consumption')"
);

const RESTORED_ANCHOR: &str = note_anchor_sql!(
    "work_restored_evidence",
    "evidence_id",
    "object.object_kind = 'work_restored_evidence'"
);

const OBSERVATION_ANCHOR: &str = note_anchor_sql!(
    "work_observations",
    "observation_id",
    "object.object_kind = 'work_observation'"
);

const HISTORY_ANCHOR: &str = "
    SELECT object.object_id, object.object_kind, record.generation_index
    FROM work_restored_records record
    CROSS JOIN objects object ON object.object_id = record.record_id
    WHERE record.work_id = ?1
      AND (json_extract(object.canonical_json, '$.history.completion.actor.session_id') = ?3
        OR EXISTS(SELECT 1 FROM json_each(object.canonical_json, '$.history.events') event
                  WHERE json_extract(event.value, '$.actor.session_id') = ?3)
        OR EXISTS(SELECT 1 FROM json_each(object.canonical_json, '$.history.notes') note
                  WHERE json_extract(note.value, '$.actor.session_id') = ?3))
    LIMIT 1
";

const ANCHOR_FAMILIES: [(&str, &str); 5] = [
    ("event", EVENT_ANCHOR),
    ("run", RUN_ANCHOR),
    ("restored", RESTORED_ANCHOR),
    ("observation", OBSERVATION_ANCHOR),
    ("history", HISTORY_ANCHOR),
];

impl SqliteStore {
    /// Open candidates and item-bound probes share the caller's advisory
    /// snapshot. Native and restored-note anchor candidates are narrowed by
    /// `objects_work_actor_session` on normalized canonical work id and actor
    /// session before joining their binding table and verifying the selected
    /// canonical record; a matched record whose canonical attribution or
    /// binding disagrees is an error, never a reason to try a weaker anchor,
    /// while unindexed projection/canonical work-id drift is reported by
    /// `verify_all` / doctor. Families stop at their first canonically verified
    /// match.
    pub(crate) fn stranded_work_children(
        &self,
        project: &ProjectId,
        session: &SessionId,
    ) -> Result<StrandedChildren, StoreError> {
        self.work_read_snapshot(|store| {
            let rows = store
                .connection
                .prepare(CANDIDATES)?
                .query_map([&project.0], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut statements: [Option<rusqlite::Statement<'_>>; ANCHOR_FAMILIES.len()] =
                [None, None, None, None, None];
            let mut previous_parent = None;
            let mut eligible_parent = None;
            let mut total = 0;
            let mut items = Vec::new();
            for (child_id, parent_id) in rows {
                if previous_parent.as_ref() != Some(&parent_id) {
                    let parent = load_work_item(&store.connection, parse_work_id(&parent_id)?)?;
                    if parent.project_id != *project || parent.lifecycle != WorkLifecycle::Completed
                    {
                        return Err(invalid("stranded parent differs from its canonical basis"));
                    }
                    eligible_parent =
                        participated(&store.connection, &mut statements, &parent, session)?
                            .then_some(parent);
                    previous_parent = Some(parent_id);
                }
                let Some(parent) = &eligible_parent else {
                    continue;
                };
                total += 1;
                if items.len() == 5 {
                    continue;
                }
                let child = load_work_item(&store.connection, parse_work_id(&child_id)?)?;
                if child.project_id != *project
                    || child.parent_id != Some(parent.work_id)
                    || child.root_id != parent.root_id
                    || child.lifecycle != WorkLifecycle::Open
                {
                    return Err(invalid("stranded child differs from its canonical basis"));
                }
                items.push((child, parent.clone()));
            }
            Ok(StrandedChildren {
                omitted: total - items.len(),
                items,
            })
        })
    }
}

fn participated<'conn>(
    connection: &'conn Connection,
    statements: &mut [Option<rusqlite::Statement<'conn>>; ANCHOR_FAMILIES.len()],
    parent: &WorkItem,
    session: &SessionId,
) -> Result<bool, StoreError> {
    let work_id = parent.work_id.0.to_string();
    let work_id_simple = parent.work_id.0.simple().to_string();
    // Fixed family order, no sort: the anchor is existential, not presentation.
    for (index, &(family, sql)) in ANCHOR_FAMILIES.iter().enumerate() {
        let statement = match &mut statements[index] {
            Some(existing) => existing,
            slot @ None => slot.insert(connection.prepare(sql)?),
        };
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        };
        let row = if family == "history" {
            statement
                .query_row(params![work_id, parent.project_id.0, session.0], map_row)
                .optional()?
        } else {
            statement
                .query_row(
                    params![work_id, parent.project_id.0, session.0, work_id_simple],
                    map_row,
                )
                .optional()?
        };
        let Some((id, kind, generation)) = row else {
            continue;
        };
        let anchor = ObjectId::from_stored(id.clone()).ok_or(StoreError::InvalidStoredKey(id))?;
        let matches = match family {
            "event" => {
                let event: WorkEvent = load_typed_work_object(connection, &anchor, "work_event")?;
                kind == "work_event"
                    && event.project_id == parent.project_id
                    && event.work_id == parent.work_id
                    && event.actor.session_id.as_ref() == Some(session)
            }
            "history" => {
                let record: RestoredRecord =
                    load_typed_work_object(connection, &anchor, "work_restored_record")?;
                kind == "work_restored_record"
                    && record.work_id == parent.work_id
                    && record.project_id == parent.project_id
                    && i64::try_from(record.generation_index).ok() == generation
                    && (record
                        .history
                        .events
                        .iter()
                        .any(|event| event.actor.session_id.as_ref() == Some(session))
                        || record
                            .history
                            .notes
                            .iter()
                            .any(|note| note.actor.session_id.as_ref() == Some(session))
                        || record
                            .history
                            .completion
                            .as_ref()
                            .is_some_and(|completion| {
                                completion.actor.session_id.as_ref() == Some(session)
                            }))
            }
            _ => {
                super::super::notes::load_note(
                    connection,
                    parent.work_id,
                    &anchor,
                    family,
                    &kind,
                    false,
                )?
                .actor
                .session_id
                .as_ref()
                    == Some(session)
            }
        };
        if !matches {
            return Err(invalid(
                "stranded parent participation differs from its canonical basis",
            ));
        }
        return Ok(true);
    }
    Ok(false)
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidWorkProjection(message.into())
}

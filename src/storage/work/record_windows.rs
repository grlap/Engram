//! Transient note/history navigation over existing canonical objects. Nothing
//! here creates identities, persists cursors, or grants execution authority.

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::super::{SqliteStore, StoreError};
use super::feeds::load_typed_work_object;
use super::notes::{NOTE_OBJECTS, WorkNoteRecord, load_note};
use super::query::{load_work_item, restored_records_for_item};
use crate::{
    ActorContext, FeedId, FeedPosition, ObjectId, ProjectId, RestoredRecord, WorkEvent, WorkId,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkRecordKind {
    Notes,
    NotesWithGates,
    History,
}

impl WorkRecordKind {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Notes | Self::NotesWithGates => "notes",
            Self::History => "history",
        }
    }

    pub(crate) fn is_notes(self) -> bool {
        matches!(self, Self::Notes | Self::NotesWithGates)
    }
}

/// Presentation families are disjoint; a structured gate is never inferred
/// from prose. Counts cover the complete index before window filtering.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkRecordFamily {
    Notes,
    Observations,
    Gates,
    History,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoredMember {
    Note(usize),
    Event(usize),
    Completion,
    SharedNote(usize),
}

/// Existing object identity, optionally selecting a member of an immutable
/// restored record. Member positions are one-based, never display ordinals.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkRecordAddress {
    pub hash: ObjectId,
    pub member: Option<RestoredMember>,
}

impl WorkRecordAddress {
    pub(crate) fn locator(&self, prefix_chars: usize) -> String {
        // A record id is 32 characters; records written earlier keep a
        // 64-character id. "Full" means the whole id, whichever it is.
        let id = self.hash.as_str();
        let prefix = &id[..prefix_chars.min(id.len())];
        match self.member {
            None => prefix.to_owned(),
            Some(RestoredMember::Note(index)) => format!("{prefix}:{index}"),
            Some(RestoredMember::Event(index)) => format!("{prefix}:event-{index}"),
            Some(RestoredMember::Completion) => format!("{prefix}:completion"),
            Some(RestoredMember::SharedNote(index)) => format!("{prefix}:shared-note-{index}"),
        }
    }
}

/// Inherited generations precede native project-feed positions. Within an
/// inherited layer the member order is derived from that immutable record.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkRecordOrder {
    pub(super) layer: u8,
    pub(super) generation: usize,
    pub(super) position: i64,
}

pub(super) fn inherited_note_family(note: &crate::WorkGraphSnapshotNote) -> WorkRecordFamily {
    if note.gate.is_some() {
        WorkRecordFamily::Gates
    } else if note
        .actor
        .provenance_chain
        .iter()
        .any(crate::domain::is_non_holder_note_marker)
    {
        WorkRecordFamily::Observations
    } else {
        WorkRecordFamily::Notes
    }
}

impl WorkRecordOrder {
    /// Only native rows have a position in this host's project feed. Inherited
    /// member order must never masquerade as a project-feed position.
    pub(crate) fn project_position(&self) -> Option<i64> {
        (self.layer == 1).then_some(self.position)
    }

    /// Order token for a portable planning decision read by explicit single ID.
    pub(crate) const fn decision() -> Self {
        Self {
            layer: 0,
            generation: 0,
            position: 0,
        }
    }
}

pub(crate) struct WorkRecordIndex {
    pub address: WorkRecordAddress,
    pub order: WorkRecordOrder,
    pub locator: String,
    /// Original immutable identity from the producing host for admitted shared
    /// notes (initial import or late addition), kept distinct from `locator`.
    pub original_id: Option<ObjectId>,
    pub record_family: WorkRecordFamily,
    family: String,
    object_kind: String,
    // Shared verified immutable bytes decoded by this snapshot's index read.
    // Member reads borrow this record, never reload its whole history.
    restored: Option<Arc<RestoredRecord>>,
    shared: Option<SharedNoteRecord>,
}

struct SharedNoteRecord {
    project: ProjectId,
    work: WorkId,
    address: WorkRecordAddress,
    note: crate::task_sync::notes::SharedNote,
}

pub(crate) enum WorkRecordContent {
    Note(WorkNoteRecord),
    Event(Box<WorkEvent>, FeedPosition),
    InheritedHistory {
        kind: String,
        summary: String,
        actor: ActorContext,
        recorded_at: DateTime<Utc>,
        /// The complete member as the record stores it, every field kept.
        member: serde_json::Value,
    },
}

/// Borrow the caller's existing snapshot or maintenance transaction. Both
/// ordinary detail and projection derivation share these navigation owners.
pub(crate) struct WorkRecordReader<'a> {
    connection: &'a rusqlite::Connection,
    superseded_cache: std::cell::RefCell<
        std::collections::BTreeMap<WorkId, super::task_sync::shared::SupersededCompletionSets>,
    >,
    restored_segment_cache: std::cell::RefCell<std::collections::BTreeMap<ObjectId, Vec<usize>>>,
}

impl<'a> WorkRecordReader<'a> {
    pub(super) fn new(connection: &'a rusqlite::Connection) -> Self {
        Self {
            connection,
            superseded_cache: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            restored_segment_cache: std::cell::RefCell::new(std::collections::BTreeMap::new()),
        }
    }

    fn event_lifecycle_segment(
        &self,
        record_id: &ObjectId,
        events: &[crate::WorkGraphSnapshotEvent],
        event_idx: usize,
    ) -> usize {
        let mut cache = self.restored_segment_cache.borrow_mut();
        let segments = cache
            .entry(record_id.clone())
            .or_insert_with(|| super::task_sync::shared::restored_event_lifecycle_segments(events));
        segments.get(event_idx).copied().unwrap_or(0)
    }

    fn superseded_sets(
        &self,
        work_id: WorkId,
    ) -> Result<std::cell::Ref<'_, super::task_sync::shared::SupersededCompletionSets>, StoreError>
    {
        if !self.superseded_cache.borrow().contains_key(&work_id) {
            let entry =
                super::task_sync::shared::superseded_completion_sets(self.connection, work_id)?;
            self.superseded_cache.borrow_mut().insert(work_id, entry);
        }
        Ok(std::cell::Ref::map(self.superseded_cache.borrow(), |map| {
            &map[&work_id]
        }))
    }
}

impl WorkRecordReader<'_> {
    /// The caller owns one read snapshot encompassing metadata and body reads.
    /// Native family classification probes stored JSON only for work evidence,
    /// the sole native kind that can carry a gate. Other kinds and restored
    /// evidence use projection metadata without loading their object bodies.
    /// These navigation probes are not canonical verification: selected content
    /// is verified by `work_record_content`, and doctor checks the full store.
    /// Both notes modes index all families; the service filters after counting
    /// so explicit detail and item-wide family totals never lose gate members.
    pub(crate) fn work_record_index(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        kind: WorkRecordKind,
    ) -> Result<Vec<WorkRecordIndex>, StoreError> {
        if load_work_item(self.connection, work_id)?.project_id != *project {
            return Err(invalid("record window cannot cross projects"));
        }
        let mut indexed = Vec::new();
        let records = restored_records_for_item(self.connection, work_id)?;
        let carried_disposals = crate::graph_snapshot::carried_disposal_layers(&records);
        for (record, carried_disposal) in records.into_iter().zip(carried_disposals) {
            // Use the verified stored identity, never re-freeze historical data.
            let stored_record_id: String = self.connection.query_row(
                "SELECT record_id FROM work_restored_records WHERE work_id = ?1 AND generation_index = ?2",
                params![work_id.0.to_string(), i64::try_from(record.generation_index).map_err(|_| invalid("record generation overflow"))?], |row| row.get(0),
            )?;
            let record_id = parse_record_id(stored_record_id)?;
            let record = Arc::new(record);
            // A deterministic presentation order, not a chronology: the
            // snapshot carries no position shared across families, so each
            // generation lists its notes, then its events, then its
            // completion, each family in the order the record stores it.
            // Carried timestamps stay data and never reorder members.
            let mut members = (1..=record.history.notes.len())
                .map(RestoredMember::Note)
                .collect::<Vec<_>>();
            if kind == WorkRecordKind::History {
                if !carried_disposal {
                    members.extend(
                        record
                            .history
                            .events
                            .iter()
                            .enumerate()
                            .filter(|(_, event)| event.kind != "shared_completion_proof")
                            .map(|(idx, _)| RestoredMember::Event(idx + 1)),
                    );
                }
                if record.history.completion.is_some() {
                    members.push(RestoredMember::Completion);
                }
            }
            for (position, member) in members.into_iter().enumerate() {
                #[cfg(test)]
                super::cost::note_index_visit();
                super::search_budget::record(self.connection)?;
                let record_family = match member {
                    RestoredMember::Note(index) => {
                        let note = &record.history.notes[index - 1];
                        inherited_note_family(note)
                    }
                    RestoredMember::SharedNote(_) => {
                        return Err(invalid("shared member in inherited record"));
                    }
                    RestoredMember::Event(_) | RestoredMember::Completion => {
                        WorkRecordFamily::History
                    }
                };
                indexed.push(WorkRecordIndex {
                    record_family,
                    address: WorkRecordAddress {
                        hash: record_id.clone(),
                        member: Some(member),
                    },
                    order: WorkRecordOrder {
                        layer: 0,
                        generation: record.generation_index,
                        position: i64::try_from(position)
                            .map_err(|_| invalid("record order overflow"))?,
                    },
                    locator: String::new(),
                    original_id: None,
                    family: "inherited".into(),
                    object_kind: "work_restored_record".into(),
                    restored: Some(Arc::clone(&record)),
                    shared: None,
                });
            }
        }
        let sql = match kind {
            WorkRecordKind::Notes | WorkRecordKind::NotesWithGates => format!(
                "SELECT notes.hash, notes.family, entry.position, entry.object_kind,
                    CASE WHEN notes.family IN ('observation', 'remote') THEN 'observations'
                         WHEN notes.family = 'restored' THEN
                             CASE WHEN notes.restored_gate THEN 'gates' ELSE 'notes' END
                         WHEN entry.object_kind = 'work_evidence' THEN
                             CASE WHEN json_type(object.canonical_json, '$.gate') = 'object'
                                  THEN 'gates' ELSE 'notes' END
                         ELSE 'notes' END
                 FROM ({NOTE_OBJECTS}) notes
                 LEFT JOIN work_feed_entries entry
                   ON entry.object_id = notes.hash AND entry.feed_kind = 'project' AND entry.feed_id = ?2
                 LEFT JOIN objects object ON notes.family = 'run'
                   AND entry.object_kind = 'work_evidence' AND object.object_id = notes.hash
                 ORDER BY entry.position"),
            WorkRecordKind::History =>
                "SELECT entry.object_id, 'event', entry.position, entry.object_kind, 'history'
                 FROM work_feed_entries entry WHERE entry.work_id = ?1 AND entry.feed_kind = 'project'
                   AND entry.feed_id = ?2 AND entry.object_kind = 'work_event' ORDER BY entry.position".into(),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query(params![work_id.0.to_string(), project.0])?;
        while let Some(row) = rows.next()? {
            #[cfg(test)]
            super::cost::note_index_visit();
            super::search_budget::record_row(self.connection, row)?;
            let position: Option<i64> = row.get(2)?;
            indexed.push(WorkRecordIndex {
                record_family: match row.get::<_, String>(4)?.as_str() {
                    "gates" => WorkRecordFamily::Gates,
                    "observations" => WorkRecordFamily::Observations,
                    "notes" => WorkRecordFamily::Notes,
                    "history" => WorkRecordFamily::History,
                    _ => return Err(invalid("unknown record family")),
                },
                address: WorkRecordAddress {
                    hash: parse_record_id(row.get(0)?)?,
                    member: None,
                },
                order: WorkRecordOrder {
                    layer: 1,
                    generation: 0,
                    position: position
                        .ok_or_else(|| invalid("record is missing its project-feed position"))?,
                },
                locator: String::new(),
                original_id: None,
                family: row.get(1)?,
                object_kind: row.get(3)?,
                restored: None,
                shared: None,
            });
        }
        for entry in &mut indexed {
            // Full locators are unambiguous without a quadratic prefix scan.
            // The detail resolver also accepts unique prefixes of eight digits.
            entry.locator = entry.address.locator(64);
        }
        Ok(indexed)
    }

    pub(crate) fn work_record_content(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        index: &WorkRecordIndex,
    ) -> Result<WorkRecordContent, StoreError> {
        self.work_record_content_with_verification_facts(project, work_id, index, true)
    }

    /// Projection derivation needs public text only. Canonical binding validation
    /// still reads the producer; suppress only its second, display-facts read.
    pub(super) fn public_note_content(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        index: &WorkRecordIndex,
    ) -> Result<WorkRecordContent, StoreError> {
        self.work_record_content_with_verification_facts(project, work_id, index, false)
    }

    fn work_record_content_with_verification_facts(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        index: &WorkRecordIndex,
        verification_facts: bool,
    ) -> Result<WorkRecordContent, StoreError> {
        if let Some(shared) = &index.shared {
            if shared.project != *project
                || shared.work != work_id
                || shared.address != index.address
            {
                return Err(invalid(&format!(
                    "shared note index binds project {} task {} member {}, requested project {} task {} member {}; read a fresh note index for the requested task",
                    shared.project.0,
                    shared.work.0,
                    shared.address.locator(64),
                    project.0,
                    work_id.0,
                    index.address.locator(64),
                )));
            }
            // The index already verified these immutable admitted bytes in its
            // read snapshot. Historical members remain valid after later writes.
            let note = &shared.note;
            return Ok(WorkRecordContent::Note(WorkNoteRecord {
                kind: crate::WorkEvidenceKind::Generic,
                summary: note.body.clone(),
                verification: None,
                refs: Vec::new(),
                gate: None,
                actor: note.author.reported(),
                recorded_at: note.recorded_at,
            }));
        }
        if let Some(member) = &index.address.member {
            let record = index
                .restored
                .as_deref()
                .ok_or_else(|| invalid("inherited member has no verified record"))?;
            if record.work_id != work_id || record.project_id != *project {
                return Err(invalid("inherited member belongs to another work item"));
            }
            let mut content = inherited_content(record, member)?;
            if matches!(member, RestoredMember::Completion)
                && crate::graph_snapshot::is_shared_completion_revision_layer(record)
                && let WorkRecordContent::InheritedHistory {
                    kind,
                    summary,
                    actor,
                    member,
                    ..
                } = &mut content
                && let Some(completion) = &record.history.completion
            {
                *kind = "shared_completion_text".into();
                *summary = format!(
                    "Shared completion text (editor not recorded): {}",
                    completion.summary
                );
                *actor = crate::task_sync::SharedActor {
                    actor_id: "unrecorded".into(),
                    actor_kind: "unrecorded".into(),
                }
                .reported();
                *member = serde_json::json!({ "text": completion.summary, "completion_actor": completion.actor, "completion_time": completion.completed_at, "editor": "not recorded" });
            }
            if matches!(member, RestoredMember::Completion) {
                let is_superseded = self
                    .superseded_sets(work_id)?
                    .generations
                    .contains(&record.generation_index);
                if is_superseded
                    && let WorkRecordContent::InheritedHistory {
                        kind,
                        summary,
                        member: value,
                        ..
                    } = &mut content
                {
                    *kind = "completed_superseded".into();
                    *summary = "Historical completion text superseded by shared task text".into();
                    if let Some(object) = value.as_object_mut() {
                        if object.contains_key("summary") {
                            object.insert(
                                "summary".into(),
                                serde_json::Value::String(summary.clone()),
                            );
                        }
                        if object.contains_key("text") {
                            object
                                .insert("text".into(), serde_json::Value::String(summary.clone()));
                        }
                    }
                }
            }
            if let RestoredMember::Event(event_index) = member
                && let Some(idx) = event_index.checked_sub(1)
                && let Some(event) = record.history.events.get(idx)
            {
                if event.completion_checkpoint
                    && {
                        let lifecycle_segment = self.event_lifecycle_segment(
                            &index.address.hash,
                            &record.history.events,
                            idx,
                        );
                        let sets = self.superseded_sets(work_id)?;
                        super::task_sync::shared::is_superseded_restored_checkpoint(
                            event,
                            record.generation_index,
                            lifecycle_segment,
                            &sets,
                        )
                    }
                    && let WorkRecordContent::InheritedHistory {
                        summary,
                        member: value,
                        ..
                    } = &mut content
                {
                    *summary =
                        "Historical completion checkpoint superseded by shared task text".into();
                    if let Some(object) = value.as_object_mut() {
                        object.insert("reason".into(), serde_json::Value::String(summary.clone()));
                    }
                } else if event.kind == "shared_completion_text" {
                    let class = self
                        .superseded_sets(work_id)?
                        .marker_classifications
                        .get(&(record.generation_index, idx))
                        .copied()
                        .unwrap_or(
                            super::task_sync::shared::RestoredMarkerClassification::SharedEdit,
                        );
                    if let WorkRecordContent::InheritedHistory {
                        kind,
                        summary,
                        actor,
                        member: value,
                        ..
                    } = &mut content
                    {
                        match class {
                            super::task_sync::shared::RestoredMarkerClassification::SupersededOriginal => {
                                *kind = "completed_superseded".into();
                                *summary =
                                    "Historical completion text superseded by shared task text"
                                        .into();
                                *actor = event.actor.clone();
                                *value = serde_json::json!({
                                    "text": summary.clone(),
                                    "completion_actor": event.actor,
                                    "completion_time": event.occurred_at,
                                });
                            }
                            super::task_sync::shared::RestoredMarkerClassification::SupersededEdit => {
                                *kind = "completed_superseded".into();
                                *summary =
                                    "Historical completion text superseded by shared task text"
                                        .into();
                                if let Some(object) = value.as_object_mut() {
                                    object.insert(
                                        "text".into(),
                                        serde_json::Value::String(summary.clone()),
                                    );
                                }
                            }
                            super::task_sync::shared::RestoredMarkerClassification::Original => {
                                *kind = "original_completion_text".into();
                                *summary = event.reason.clone().unwrap_or_default();
                                *actor = event.actor.clone();
                                *value = serde_json::json!({
                                    "summary": event.reason,
                                    "completed_at": event.occurred_at,
                                    "actor": event.actor,
                                });
                            }
                            super::task_sync::shared::RestoredMarkerClassification::SharedEdit => {}
                        }
                    }
                }
            }
            return Ok(content);
        }
        if index.family == "event" {
            let event: WorkEvent =
                load_typed_work_object(self.connection, &index.address.hash, "work_event")?;
            if event.work_id != work_id || event.project_id != *project {
                return Err(invalid("history event belongs to another work item"));
            }
            return Ok(WorkRecordContent::Event(
                Box::new(event),
                FeedPosition {
                    feed: FeedId::Project(project.clone()),
                    position: index.order.position,
                },
            ));
        }
        Ok(WorkRecordContent::Note(load_note(
            self.connection,
            work_id,
            &index.address.hash,
            &index.family,
            &index.object_kind,
            verification_facts,
        )?))
    }
}

impl SqliteStore {
    /// Keyed lookup for a bare full original record ID (32 or 64 lowercase hex)
    /// without enumerating unrelated notes, gates, restored layers, or history.
    /// When `id` is 32 hex chars, uses O(log N) PK range seeks `[id, upper)`
    /// on local tables so 32-hex unique prefixes of legacy 64-hex local record
    /// IDs continue to resolve (and surface ambiguity if both match).
    /// Returns `(local_matches, alias_matches)` scoped strictly to `item`.
    pub(crate) fn lookup_full_id_note_matches(
        &self,
        project: &ProjectId,
        item: &crate::WorkItem,
        id: &ObjectId,
    ) -> Result<(Vec<WorkRecordIndex>, Vec<WorkRecordIndex>), StoreError> {
        if item.project_id != *project {
            return Err(invalid("record lookup cannot cross projects"));
        }
        let work_id = item.work_id;
        let work_id_str = work_id.0.to_string();
        let lower = id.as_str();
        let upper = hex_prefix_upper_bound(lower);
        let mut local_matches = Vec::new();
        // 1. Keyed native note/observation/gate/restored-evidence match (O(log N) PK seek per branch).
        //    Unary `+work_id` prevents SQLite's heuristic planner from picking a
        //    `work_id` index over the primary-key range seek on the record ID.
        let mut statement = self.connection.prepare_cached(
            "SELECT notes.hash, notes.family, entry.position, entry.object_kind,
                CASE WHEN notes.family IN ('observation', 'remote') THEN 'observations'
                     WHEN notes.family = 'restored' THEN
                         CASE WHEN notes.restored_gate THEN 'gates' ELSE 'notes' END
                     WHEN entry.object_kind = 'work_evidence' THEN
                         CASE WHEN json_type(object.canonical_json, '$.gate') = 'object'
                              THEN 'gates' ELSE 'notes' END
                     ELSE 'notes' END
             FROM (
                 SELECT evidence_id AS hash, 'run' AS family, NULL AS restored_gate
                 FROM work_run_evidence WHERE evidence_id >= ?3 AND evidence_id < ?4 AND +work_id = ?1
                 UNION ALL
                 SELECT evidence_id, 'restored', gate_name IS NOT NULL
                 FROM work_restored_evidence WHERE evidence_id >= ?3 AND evidence_id < ?4 AND +work_id = ?1
                 UNION ALL
                 SELECT observation_id, 'observation', NULL
                 FROM work_observations WHERE observation_id >= ?3 AND observation_id < ?4 AND +work_id = ?1
                 UNION ALL
                 SELECT object.object_id, 'remote', NULL
                 FROM objects object CROSS JOIN work_items item
                 WHERE object.object_id >= ?3 AND object.object_id < ?4
                   AND +object.object_kind = 'remote_verification_association'
                   AND item.work_id = ?1
                   AND +json_extract(CAST(object.canonical_json AS TEXT), '$.request.association.binding.work_id') = ?1
                   AND json_extract(CAST(object.canonical_json AS TEXT), '$.project_id') = item.project_id
                   AND EXISTS(SELECT 1 FROM work_feed_entries entry
                     WHERE entry.feed_kind = 'root_work' AND entry.feed_id = item.root_id
                       AND entry.object_id = object.object_id)
             ) notes
             LEFT JOIN work_feed_entries entry
               ON entry.object_id = notes.hash AND entry.feed_kind = 'project' AND entry.feed_id = ?2
             LEFT JOIN objects object ON notes.family = 'run'
               AND entry.object_kind = 'work_evidence' AND object.object_id = notes.hash",
        )?;
        let mut rows = statement.query(params![work_id_str, project.0, lower, upper.as_str()])?;
        while let Some(row) = rows.next()? {
            let position: Option<i64> = row.get(2)?;
            let address = WorkRecordAddress {
                hash: parse_record_id(row.get(0)?)?,
                member: None,
            };
            local_matches.push(WorkRecordIndex {
                record_family: match row.get::<_, String>(4)?.as_str() {
                    "gates" => WorkRecordFamily::Gates,
                    "observations" => WorkRecordFamily::Observations,
                    "notes" => WorkRecordFamily::Notes,
                    "history" => WorkRecordFamily::History,
                    _ => return Err(invalid("unknown record family")),
                },
                locator: address.locator(64),
                original_id: None,
                address,
                order: WorkRecordOrder {
                    layer: 1,
                    generation: 0,
                    position: position
                        .ok_or_else(|| invalid("record is missing its project-feed position"))?,
                },
                family: row.get(1)?,
                object_kind: row.get(3)?,
                restored: None,
                shared: None,
            });
        }
        drop(rows);
        #[cfg(test)]
        super::cost::sql("lookup_full_id_native_notes", &statement);
        drop(statement);

        // 2. If `id` names (or is a 32-hex prefix of) a bare restored record or
        //    shared-note planning record on this task without its `:member`
        //    index, surface its member locators as ambiguity candidates without
        //    scanning unrelated records. Unary `+work_id` forces the UNIQUE
        //    `record_id` index seek on `work_restored_records`.
        let mut restored_stmt = self.connection.prepare_cached(
            "SELECT record_id, generation_index FROM work_restored_records
             WHERE +work_id = ?1 AND record_id >= ?2 AND record_id < ?3
             ORDER BY generation_index",
        )?;
        let restored_rows: Vec<(String, i64)> = restored_stmt
            .query_map(params![work_id_str, lower, upper.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        super::cost::sql("lookup_full_id_restored_records", &restored_stmt);
        for (restored_id_str, generation_index) in restored_rows {
            let restored_id = parse_record_id(restored_id_str)?;
            let record: RestoredRecord =
                load_typed_work_object(&self.connection, &restored_id, "work_restored_record")?;
            if record.work_id == work_id && record.project_id == *project {
                let record = Arc::new(record);
                let generation = usize::try_from(generation_index)
                    .map_err(|_| invalid("restored generation is negative"))?;
                for idx in 1..=record.history.notes.len() {
                    let member = RestoredMember::Note(idx);
                    let address = WorkRecordAddress {
                        hash: restored_id.clone(),
                        member: Some(member),
                    };
                    let note = &record.history.notes[idx - 1];
                    local_matches.push(WorkRecordIndex {
                        locator: address.locator(64),
                        original_id: None,
                        address,
                        order: WorkRecordOrder {
                            layer: 0,
                            generation,
                            position: i64::try_from(idx - 1)
                                .map_err(|_| invalid("member position overflow"))?,
                        },
                        record_family: inherited_note_family(note),
                        family: "restored".into(),
                        object_kind: "work_restored_record".into(),
                        restored: Some(Arc::clone(&record)),
                        shared: None,
                    });
                }
            }
        }
        let mut planning_stmt = self.connection.prepare_cached(
            "SELECT record_id, position, document_json
             FROM work_task_sync_planning_members INDEXED BY work_task_sync_planning_members_record
             WHERE project_id = ?1
               AND work_id = ?2
               AND record_id >= ?3
               AND record_id < ?4
               AND document_json IS NOT NULL",
        )?;
        let planning_records: Vec<(String, i64, Vec<u8>)> = planning_stmt
            .query_map(
                params![project.0, work_id_str, lower, upper.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        super::cost::sql("lookup_full_id_planning_records", &planning_stmt);
        for (planning_record_str, position, document_json) in planning_records {
            let document: crate::task_sync::TaskDocument = serde_json::from_slice(&document_json)?;
            if document.notes.is_empty() {
                continue;
            }
            let planning_record_id = parse_record_id(planning_record_str.clone())?;
            let mut admitted_stmt = self.connection.prepare_cached(
                "SELECT record_id, note_index, note_json
                 FROM work_task_sync_admitted_notes
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND note_id = ?3",
            )?;
            let mut planning_rows = Vec::new();
            for doc_note in &document.notes {
                let row: Option<(String, i64, Vec<u8>)> = admitted_stmt
                    .query_row(
                        params![project.0, work_id_str, doc_note.id.as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                #[cfg(test)]
                super::cost::sql("lookup_full_id_planning_admitted_notes", &admitted_stmt);
                if let Some((admitted_record_id, admitted_index, admitted_json)) = row
                    && admitted_record_id == planning_record_str
                {
                    if super::task_sync::shared::lookup_initial_origin_note(
                        &self.connection,
                        item,
                        &doc_note.id,
                    )?
                    .is_some()
                    {
                        continue;
                    }
                    let native: bool = self.connection.query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM ({}) notes WHERE notes.hash=?2)",
                            super::notes::NOTE_OBJECTS
                        ),
                        params![work_id_str, doc_note.id.as_str()],
                        |row| row.get(0),
                    )?;
                    if native {
                        continue;
                    }
                    planning_rows.push((doc_note.id.clone(), admitted_index, admitted_json));
                }
            }
            planning_rows.sort_by_key(|(_, admitted_index, _)| *admitted_index);
            for (note_id, admitted_index, admitted_json) in planning_rows {
                let index = usize::try_from(admitted_index)
                    .map_err(|_| invalid("admitted note first-admission index is negative"))?;
                let note: crate::task_sync::notes::SharedNote =
                    serde_json::from_slice(&admitted_json)?;
                let address = WorkRecordAddress {
                    hash: planning_record_id.clone(),
                    member: Some(RestoredMember::SharedNote(index + 1)),
                };
                local_matches.push(WorkRecordIndex {
                    locator: address.locator(64),
                    original_id: Some(note_id),
                    address: address.clone(),
                    order: WorkRecordOrder {
                        layer: 1,
                        generation: 0,
                        position,
                    },
                    record_family: WorkRecordFamily::Notes,
                    family: "reported".into(),
                    object_kind: super::task_sync::folder::IMPORT_PLANNING_KIND.into(),
                    restored: None,
                    shared: Some(SharedNoteRecord {
                        project: project.clone(),
                        work: work_id,
                        address,
                        note,
                    }),
                });
            }
        }

        // 3. Keyed admitted shared-note alias matches (initial origin + late admitted).
        //    Suppress self-echoes when this host already holds the exact native
        //    note/observation/gate with the same full ID, while preserving
        //    ambiguity if a distinct legacy 64-hex local record shares a 32-hex
        //    prefix (`row.address.hash != *id`).
        let mut alias_matches = Vec::new();
        let exact_native_match = local_matches
            .iter()
            .any(|row| row.address.member.is_none() && row.address.hash == *id);
        let mut in_origin = exact_native_match;
        if !exact_native_match
            && let Some((origin_record_id, idx, origin_note_count)) =
                super::task_sync::shared::lookup_initial_origin_note(&self.connection, item, id)?
        {
            in_origin = true;
            let record: RestoredRecord = load_typed_work_object(
                &self.connection,
                &origin_record_id,
                "work_restored_record",
            )?;
            if record.work_id == work_id
                && record.project_id == *project
                && record.history.notes.len() == origin_note_count
            {
                let note = &record.history.notes[idx];
                let member = RestoredMember::Note(idx + 1);
                let address = WorkRecordAddress {
                    hash: origin_record_id,
                    member: Some(member),
                };
                let generation = record.generation_index;
                alias_matches.push(WorkRecordIndex {
                    locator: address.locator(64),
                    original_id: Some(id.clone()),
                    address,
                    order: WorkRecordOrder {
                        layer: 0,
                        generation,
                        position: i64::try_from(idx)
                            .map_err(|_| invalid("member position overflow"))?,
                    },
                    record_family: inherited_note_family(note),
                    family: "restored".into(),
                    object_kind: "work_restored_record".into(),
                    restored: Some(Arc::new(record)),
                    shared: None,
                });
            }
        }
        if !in_origin {
            use rusqlite::OptionalExtension as _;
            let late: Option<(String, i64, Vec<u8>, i64)> = self
                .connection
                .prepare_cached(
                    "SELECT admitted.record_id, admitted.note_index, admitted.note_json, entry.position
                     FROM work_task_sync_admitted_notes AS admitted
                     JOIN work_feed_entries AS entry
                       ON entry.feed_kind = 'project'
                      AND entry.feed_id = admitted.project_id
                      AND entry.object_id = admitted.record_id
                     WHERE admitted.project_id = ?1
                       AND admitted.work_id = ?2
                       AND admitted.note_id = ?3
                     LIMIT 1",
                )?
                .query_row(params![project.0, work_id_str, id.as_str()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                })
                .optional()?;
            if let Some((record_str, admitted_index, admitted_json, position)) = late {
                let record = parse_record_id(record_str)?;
                let index = usize::try_from(admitted_index)
                    .map_err(|_| invalid("admitted note first-admission index is negative"))?;
                let note: crate::task_sync::notes::SharedNote =
                    serde_json::from_slice(&admitted_json)?;
                if note.id != *id {
                    return Err(invalid("admitted note record differs from note identity"));
                }
                let address = WorkRecordAddress {
                    hash: record,
                    member: Some(RestoredMember::SharedNote(index + 1)),
                };
                alias_matches.push(WorkRecordIndex {
                    locator: address.locator(64),
                    original_id: Some(id.clone()),
                    address: address.clone(),
                    order: WorkRecordOrder {
                        layer: 1,
                        generation: 0,
                        position,
                    },
                    record_family: WorkRecordFamily::Notes,
                    family: "reported".into(),
                    object_kind: super::task_sync::folder::IMPORT_PLANNING_KIND.into(),
                    restored: None,
                    shared: Some(SharedNoteRecord {
                        project: project.clone(),
                        work: work_id,
                        address,
                        note,
                    }),
                });
            }
        }
        Ok((local_matches, alias_matches))
    }

    /// Keyed check for whether `prefix` (8–64 lowercase hex) matches a local-only
    /// history record on THIS task without enumerating the history window.
    pub(crate) fn task_has_history_prefix(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        prefix: &str,
    ) -> Result<bool, StoreError> {
        let work_id_str = work_id.0.to_string();
        let upper = hex_prefix_upper_bound(prefix);
        let event_match: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM work_feed_entries
                     WHERE feed_kind = 'project'
                       AND feed_id = ?1
                       AND object_id >= ?2
                       AND object_id < ?3
                       AND object_kind = 'work_event'
                       AND work_id = ?4
                 )",
            )?
            .query_row(
                params![project.0, prefix, upper.as_str(), work_id_str],
                |row| row.get(0),
            )?;
        if event_match {
            return Ok(true);
        }
        let mut restored_history_stmt = self.connection.prepare_cached(
            "SELECT record_id FROM work_restored_records
             WHERE +work_id = ?1 AND record_id >= ?2 AND record_id < ?3",
        )?;
        let restored_ids: Vec<String> = restored_history_stmt
            .query_map(params![work_id_str, prefix, upper.as_str()], |row| {
                row.get(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        super::cost::sql("lookup_full_id_history_restored", &restored_history_stmt);
        for stored in restored_ids {
            let record_id = parse_record_id(stored)?;
            let record: RestoredRecord =
                load_typed_work_object(&self.connection, &record_id, "work_restored_record")?;
            if record.work_id == work_id
                && record.project_id == *project
                && (!record.history.events.is_empty() || record.history.completion.is_some())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn work_record_index(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        kind: WorkRecordKind,
    ) -> Result<Vec<WorkRecordIndex>, StoreError> {
        let mut indexed =
            WorkRecordReader::new(&self.connection).work_record_index(project, work_id, kind)?;
        let item = load_work_item(&self.connection, work_id)?;
        let shared = super::task_sync::shared::shared_note_index(&self.connection, &item)?;
        if let Some((origin_record_id, origin_note_ids)) = shared.initial_origin {
            for entry in &mut indexed {
                if entry.address.hash == origin_record_id
                    && let Some(RestoredMember::Note(index)) = entry.address.member
                    && let Some(record) = entry.restored.as_deref()
                    && record.history.notes.len() == origin_note_ids.len()
                    && let Some(original) =
                        index.checked_sub(1).and_then(|i| origin_note_ids.get(i))
                {
                    entry.original_id = Some(original.clone());
                }
            }
        }
        for member in shared.additional {
            let address = WorkRecordAddress {
                hash: member.record,
                member: Some(RestoredMember::SharedNote(member.index)),
            };
            let original_id = Some(member.note.id.clone());
            indexed.push(WorkRecordIndex {
                locator: address.locator(64),
                original_id,
                address: address.clone(),
                order: WorkRecordOrder {
                    layer: 1,
                    generation: 0,
                    position: member.position,
                },
                record_family: WorkRecordFamily::Notes,
                family: "reported".into(),
                object_kind: super::task_sync::folder::IMPORT_PLANNING_KIND.into(),
                restored: None,
                shared: Some(SharedNoteRecord {
                    project: project.clone(),
                    work: work_id,
                    address,
                    note: member.note,
                }),
            });
        }
        indexed.sort_by(|left, right| {
            left.order
                .cmp(&right.order)
                .then_with(|| match (&left.address.member, &right.address.member) {
                    (
                        Some(RestoredMember::SharedNote(left)),
                        Some(RestoredMember::SharedNote(right)),
                    ) => left.cmp(right),
                    _ => std::cmp::Ordering::Equal,
                })
                .then_with(|| left.locator.cmp(&right.locator))
        });
        Ok(indexed)
    }

    pub(crate) fn work_record_reader(&self) -> WorkRecordReader<'_> {
        WorkRecordReader::new(&self.connection)
    }

    pub(crate) fn work_record_content(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        index: &WorkRecordIndex,
    ) -> Result<WorkRecordContent, StoreError> {
        self.work_record_reader()
            .work_record_content(project, work_id, index)
    }

    #[cfg(test)]
    pub(crate) fn work_record_content_for_search(
        &self,
        project: &ProjectId,
        work_id: WorkId,
        index: &WorkRecordIndex,
    ) -> Result<WorkRecordContent, StoreError> {
        WorkRecordReader::new(&self.connection).public_note_content(project, work_id, index)
    }
}

fn inherited_content(
    record: &RestoredRecord,
    member: &RestoredMember,
) -> Result<WorkRecordContent, StoreError> {
    Ok(match *member {
        RestoredMember::SharedNote(_) => {
            return Err(invalid("shared member is not a restored-record member"));
        }
        RestoredMember::Note(index) => {
            let note = record
                .history
                .notes
                .get(
                    index
                        .checked_sub(1)
                        .ok_or_else(|| invalid("invalid note member"))?,
                )
                .ok_or_else(|| invalid("missing note member"))?
                .clone();
            WorkRecordContent::Note(WorkNoteRecord {
                kind: note.evidence_kind,
                summary: note.summary,
                verification: None,
                refs: note.refs,
                gate: note.gate.map(|gate| crate::GateEvidenceRecord {
                    schema_version: crate::domain::SCHEMA_VERSION,
                    name: gate.name,
                    passed: gate.passed,
                    failed: gate.failed,
                    previous: None,
                }),
                actor: note.actor,
                recorded_at: note.recorded_at,
            })
        }
        RestoredMember::Event(index) => {
            let event = record
                .history
                .events
                .get(
                    index
                        .checked_sub(1)
                        .ok_or_else(|| invalid("invalid event member"))?,
                )
                .ok_or_else(|| invalid("missing event member"))?
                .clone();
            if event.kind == "shared_completion_proof" {
                return Err(invalid(
                    "internal completion proof marker is not a history detail",
                ));
            }
            if event.kind == "shared_completion_text" {
                let member = serde_json::json!({
                    "text": event.reason,
                    "completion_actor": event.actor,
                    "completion_time": event.occurred_at,
                    "editor": "not recorded"
                });
                return Ok(WorkRecordContent::InheritedHistory {
                    summary: "Shared completion text; editor not recorded".into(),
                    kind: "shared_completion_text".into(),
                    actor: crate::task_sync::SharedActor {
                        actor_id: "unrecorded".into(),
                        actor_kind: "unrecorded".into(),
                    }
                    .reported(),
                    recorded_at: event.occurred_at,
                    member,
                });
            }
            let member = serde_json::to_value(&event)?;
            WorkRecordContent::InheritedHistory {
                summary: event.reason.unwrap_or_else(|| event.kind.clone()),
                kind: if event.kind == "disposed" && event.actor.is_task_sync_reported() {
                    "disposal_reported".into()
                } else {
                    event.kind
                },
                actor: event.actor,
                recorded_at: event.occurred_at,
                member,
            }
        }
        RestoredMember::Completion => {
            let completion = record
                .history
                .completion
                .as_ref()
                .ok_or_else(|| invalid("missing completion member"))?;
            WorkRecordContent::InheritedHistory {
                kind: "completed".into(),
                summary: completion.summary.clone(),
                actor: completion.actor.clone(),
                recorded_at: completion.completed_at,
                member: serde_json::to_value(completion)?,
            }
        }
    })
}

/// Computes the tight exclusive upper bound for a non-empty lowercase hex
/// prefix under SQLite's `BINARY` collation (`'0'..='9'`, `'a'..='f'`).
/// Incrementing the final ASCII byte (`<= 0x66`) always yields a valid ASCII
/// byte (`':'` after `'9'`, `'g'` after `'f'`) strictly above every string
/// sharing `prefix` and strictly below every greater hex string.
fn hex_prefix_upper_bound(prefix: &str) -> String {
    let mut bytes = prefix.as_bytes().to_vec();
    if let Some(last) = bytes.last_mut() {
        *last = last.saturating_add(1);
    }
    String::from_utf8(bytes).unwrap_or_else(|_| format!("{prefix}\u{7f}"))
}

fn parse_record_id(raw: String) -> Result<ObjectId, StoreError> {
    ObjectId::from_stored(raw.clone()).ok_or(StoreError::InvalidStoredKey(raw))
}
fn invalid(message: &str) -> StoreError {
    StoreError::InvalidWorkProjection(message.into())
}

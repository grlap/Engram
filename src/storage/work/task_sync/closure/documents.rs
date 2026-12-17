//! Embedded documents and identity witnesses with their immutable member paths.
//! Ordinary native events do not enter this projection.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use super::super::{
    ImportOrigin, ORIGIN_KIND, baseline::TaskSyncImportPlanning, folder::IMPORT_PLANNING_KIND,
};
use crate::{
    CanonicalObject, ObjectId, ProjectId, WorkId,
    storage::StoreError,
    task_sync::{
        TaskDocument,
        delta::{BootstrapMember, BootstrapMembers, CheckpointSeed},
        ledger::{EVENT_KIND, Event, Transition},
        reconciliation::{SHARED_VERSION_KIND, SharedImportVersion},
    },
};

#[cfg(test)]
thread_local! {
    pub(in crate::storage::work) static PROJECTOR_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Member {
    record: String,
    work: String,
    project: String,
    path: String,
    document: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Identity {
    record: String,
    work: String,
    family: String,
    machine: String,
    value: String,
    path: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ActivityOwner {
    machine: String,
    activity_id: String,
    project: String,
    work: String,
    actor: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ActivityWitness {
    machine: String,
    activity_id: String,
    state_revision: String,
    event_id: String,
    notice: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct OriginDecision {
    project: String,
    work: String,
    decision_id: String,
    record: String,
    index: i64,
    decision: Vec<u8>,
}

#[derive(Default, Eq, PartialEq)]
struct Rows {
    members: BTreeSet<Member>,
    identities: BTreeSet<Identity>,
    activity_owners: BTreeSet<ActivityOwner>,
    activity_witnesses: BTreeSet<ActivityWitness>,
    origin_decisions: BTreeSet<OriginDecision>,
}

pub(in crate::storage::work) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_document_members (
             record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             work_id TEXT NOT NULL,
             project_id TEXT NOT NULL,
             member_path TEXT NOT NULL,
             document_json BLOB,
             PRIMARY KEY(record_id, work_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_shared_identity_members (
             record_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             family TEXT NOT NULL CHECK(family IN ('note','activity')),
             machine TEXT NOT NULL,
             value TEXT NOT NULL,
             member_path TEXT NOT NULL,
             PRIMARY KEY(record_id, work_id, family, machine, value),
             FOREIGN KEY(record_id, work_id)
                 REFERENCES work_task_sync_document_members(record_id, work_id) ON DELETE CASCADE
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_task_sync_shared_identity_lookup
             ON work_task_sync_shared_identity_members
                 (family, machine, value, record_id, work_id);
         CREATE TABLE IF NOT EXISTS work_task_sync_activity_owners (
             machine TEXT NOT NULL,
             activity_id TEXT NOT NULL,
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             actor_json BLOB NOT NULL,
             PRIMARY KEY(machine, activity_id, project_id, work_id, actor_json)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_task_sync_activity_witnesses (
             machine TEXT NOT NULL,
             activity_id TEXT NOT NULL,
             state_revision TEXT NOT NULL,
             event_id TEXT NOT NULL,
             notice_json BLOB NOT NULL,
             PRIMARY KEY(machine, activity_id, state_revision, event_id, notice_json)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_task_sync_activity_witness_event
             ON work_task_sync_activity_witnesses (machine, activity_id, event_id);
         CREATE TABLE IF NOT EXISTS work_task_sync_origin_decisions (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             decision_id TEXT NOT NULL,
             record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             decision_index INTEGER NOT NULL CHECK(decision_index >= 0),
             decision_json BLOB NOT NULL,
             PRIMARY KEY(project_id, work_id, decision_id, record_id)
         ) STRICT, WITHOUT ROWID;",
    )?;
    Ok(())
}

fn pointer(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

pub(in crate::storage::work::task_sync) struct DocumentIdentity {
    pub family: &'static str,
    pub machine: String,
    pub value: String,
    pub path: String,
}

pub(in crate::storage::work::task_sync) fn document_identities(
    document: &TaskDocument,
) -> Vec<DocumentIdentity> {
    document
        .notes
        .iter()
        .enumerate()
        .map(|(index, note)| DocumentIdentity {
            family: "note",
            machine: String::new(),
            value: note.id.to_string(),
            path: format!("/notes/{index}"),
        })
        .chain(
            document
                .decisions
                .iter()
                .enumerate()
                .map(|(index, decision)| DocumentIdentity {
                    family: "note",
                    machine: String::new(),
                    value: decision.id.to_string(),
                    path: format!("/decisions/{index}"),
                }),
        )
        .chain(document.activity.iter().flat_map(|(machine, notices)| {
            notices.keys().map(move |id| DocumentIdentity {
                family: "activity",
                machine: machine.clone(),
                value: id.to_string(),
                path: format!("/activity/{}/{}", pointer(machine), pointer(id.as_str())),
            })
        }))
        .collect()
}

impl Rows {
    fn member(
        &mut self,
        record: &ObjectId,
        project: &ProjectId,
        work: WorkId,
        path: &str,
        document: Option<&TaskDocument>,
    ) -> Result<(), StoreError> {
        self.members.insert(Member {
            record: record.as_str().into(),
            work: work.0.to_string(),
            project: project.0.clone(),
            path: path.to_owned(),
            document: document.map(serde_json::to_vec).transpose()?,
        });
        let Some(document) = document else {
            return Ok(());
        };
        for identity in document_identities(document) {
            self.identity(
                record,
                work,
                identity.family,
                &identity.machine,
                &identity.value,
                format!("{path}{}", identity.path),
            );
        }
        let work_str = work.0.to_string();
        for (machine, notices) in &document.activity {
            for (activity_id, notice) in notices {
                self.activity_owners.insert(ActivityOwner {
                    machine: machine.clone(),
                    activity_id: activity_id.as_str().into(),
                    project: project.0.clone(),
                    work: work_str.clone(),
                    actor: serde_json::to_vec(&notice.actor)?,
                });
                self.activity_witnesses.insert(ActivityWitness {
                    machine: machine.clone(),
                    activity_id: activity_id.as_str().into(),
                    state_revision: notice.state_revision.to_string(),
                    event_id: notice.event_id.as_str().into(),
                    notice: serde_json::to_vec(notice)?,
                });
            }
        }
        Ok(())
    }

    fn identity(
        &mut self,
        record: &ObjectId,
        work: WorkId,
        family: &str,
        machine: &str,
        value: &str,
        path: String,
    ) {
        self.identities.insert(Identity {
            record: record.as_str().into(),
            work: work.0.to_string(),
            family: family.into(),
            machine: machine.into(),
            value: value.into(),
            path,
        });
    }

    fn write(&self, connection: &Connection) -> Result<(), StoreError> {
        for row in &self.members {
            connection.execute(
                "INSERT INTO work_task_sync_document_members
                (record_id,work_id,project_id,member_path,document_json) VALUES (?1,?2,?3,?4,?5)",
                params![row.record, row.work, row.project, row.path, row.document],
            )?;
        }
        for row in &self.identities {
            connection.execute(
                "INSERT INTO work_task_sync_shared_identity_members
                (record_id,work_id,family,machine,value,member_path) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    row.record,
                    row.work,
                    row.family,
                    row.machine,
                    row.value,
                    row.path
                ],
            )?;
        }
        for row in &self.activity_owners {
            connection.execute(
                "INSERT OR IGNORE INTO work_task_sync_activity_owners
                (machine,activity_id,project_id,work_id,actor_json) VALUES (?1,?2,?3,?4,?5)",
                params![
                    row.machine,
                    row.activity_id,
                    row.project,
                    row.work,
                    row.actor
                ],
            )?;
        }
        for row in &self.activity_witnesses {
            connection.execute(
                "INSERT OR IGNORE INTO work_task_sync_activity_witnesses
                (machine,activity_id,state_revision,event_id,notice_json) VALUES (?1,?2,?3,?4,?5)",
                params![
                    row.machine,
                    row.activity_id,
                    row.state_revision,
                    row.event_id,
                    row.notice
                ],
            )?;
        }
        for row in &self.origin_decisions {
            connection.execute(
                "INSERT OR IGNORE INTO work_task_sync_origin_decisions
                (project_id,work_id,decision_id,record_id,decision_index,decision_json)
                VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    row.project,
                    row.work,
                    row.decision_id,
                    row.record,
                    row.index,
                    row.decision
                ],
            )?;
        }
        Ok(())
    }
}

fn derive(kind: &str, object: &CanonicalObject) -> Result<Rows, StoreError> {
    derive_bytes(kind, object.key(), object.bytes(), false)
}

fn derive_bytes(
    kind: &str,
    object_id: &ObjectId,
    bytes: &[u8],
    syntax_first: bool,
) -> Result<Rows, StoreError> {
    let decode = |bytes: &[u8]| {
        if syntax_first {
            CanonicalObject::decode_bytes_syntax_first::<ImportOrigin>(object_id, bytes)
        } else {
            CanonicalObject::decode_bytes(bytes)
        }
    };
    let mut rows = Rows::default();
    match kind {
        ORIGIN_KIND => {
            let origin: ImportOrigin = decode(bytes)?;
            rows.member(
                object_id,
                &origin.project_id,
                origin.task.id,
                "/task",
                Some(&origin.task),
            )?;
            let work_str = origin.task.id.0.to_string();
            for (index, decision) in origin.task.decisions.iter().enumerate() {
                let index = i64::try_from(index).map_err(|_| {
                    StoreError::InvalidWorkProjection(
                        "origin decision index exceeds SQLite integer bound".into(),
                    )
                })?;
                rows.origin_decisions.insert(OriginDecision {
                    project: origin.project_id.0.clone(),
                    work: work_str.clone(),
                    decision_id: decision.id.as_str().into(),
                    record: object_id.as_str().into(),
                    index,
                    decision: serde_json::to_vec(decision)?,
                });
            }
        }
        SHARED_VERSION_KIND => {
            let version: SharedImportVersion = if syntax_first {
                CanonicalObject::decode_bytes_syntax_first(object_id, bytes)?
            } else {
                CanonicalObject::decode_bytes(bytes)?
            };
            rows.member(
                object_id,
                &version.project_id,
                version.task.id,
                "/task",
                Some(&version.task),
            )?;
        }
        IMPORT_PLANNING_KIND => {
            let planning: TaskSyncImportPlanning = if syntax_first {
                CanonicalObject::decode_bytes_syntax_first(object_id, bytes)?
            } else {
                CanonicalObject::decode_bytes(bytes)?
            };
            planning.validate(&planning.project_id)?;
            for (work, document) in &planning.changes {
                rows.member(
                    object_id,
                    &planning.project_id,
                    *work,
                    &format!("/changes/{}", work.0),
                    document.as_ref(),
                )?;
            }
        }
        EVENT_KIND => {
            let event: Event = if syntax_first {
                CanonicalObject::decode_bytes_syntax_first(object_id, bytes)?
            } else {
                CanonicalObject::decode_bytes(bytes)?
            };
            let delta = match &event.transition {
                Transition::DeltaPrepared { intent, payload } => {
                    Some((intent.as_ref(), payload.as_ref()))
                }
                Transition::PlanningSuccessorPrepared { recipe, payload } => {
                    Some((&recipe.request.intent, payload.as_ref()))
                }
                _ => None,
            };
            if let Some((intent, payload)) = delta {
                payload.validate_historical_declared(intent)?;
                for (work, document) in &payload.documents {
                    rows.member(
                        object_id,
                        &payload.project_id,
                        *work,
                        &format!("/transition/payload/documents/{}", work.0),
                        document.as_ref(),
                    )?;
                }
            }
            if let Transition::CustodyCheckpoint { checkpoint } = &event.transition
                && let Some(seed) = &checkpoint.seed
            {
                let crate::FeedId::Project(project) = &checkpoint.local_cut.position.feed else {
                    return Err(StoreError::InvalidWorkProjection(
                        "checkpoint requires a project feed".into(),
                    ));
                };
                let members = match seed {
                    CheckpointSeed::Incoming { members, .. }
                    | CheckpointSeed::PreparedExport { members, .. } => members,
                };
                if let BootstrapMembers::Captured { members } = members {
                    for (work, member) in members {
                        if let BootstrapMember::Document { task } = member {
                            rows.member(
                                object_id,
                                project,
                                *work,
                                &format!(
                                    "/transition/checkpoint/seed/members/members/{}/task",
                                    work.0
                                ),
                                Some(task),
                            )?;
                        }
                    }
                }
            }
        }
        _ => {
            CanonicalObject::stored(object_id, bytes.to_vec())?;
            return Err(StoreError::InvalidWorkProjection(
                "unsupported embedded document record kind".into(),
            ));
        }
    }
    Ok(rows)
}

/// Resolve one immutable owner's member without relying on disposable rows.
/// Repair and cold bootstrap share the same member-path derivation as writers.
pub(in crate::storage::work::task_sync) fn canonical_members(
    kind: &str,
    object: &CanonicalObject,
    project: &ProjectId,
) -> Result<std::collections::BTreeMap<WorkId, TaskDocument>, StoreError> {
    canonical_members_bytes(kind, object.key(), object.bytes(), project)
}

pub(in crate::storage::work::task_sync) fn canonical_members_bytes(
    kind: &str,
    object_id: &ObjectId,
    bytes: &[u8],
    project: &ProjectId,
) -> Result<std::collections::BTreeMap<WorkId, TaskDocument>, StoreError> {
    let rows = derive_bytes(kind, object_id, bytes, false)?;
    let mut members = std::collections::BTreeMap::new();
    for member in rows.members {
        if member.project != project.0 {
            return Err(StoreError::InvalidWorkProjection(
                "canonical source member belongs to another project".into(),
            ));
        }
        if let Some(bytes) = member.document {
            let task: TaskDocument = serde_json::from_slice(&bytes)?;
            members.insert(task.id, task);
        }
    }
    Ok(members)
}

/// The caller admits the canonical record and owns its transaction. This
/// transformation reads no task, origin, prior version or activity history.
pub(in crate::storage::work) fn record_on(
    connection: &Connection,
    kind: &str,
    object: &CanonicalObject,
) -> Result<(), StoreError> {
    #[cfg(test)]
    PROJECTOR_CALLS.with(|count| count.set(count.get() + 1));
    derive(kind, object)?.write(connection)?;
    super::graph::record_on(connection, kind, object)
}

fn expected(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
) -> Result<(Rows, Vec<String>), StoreError> {
    let mut rows = Rows::default();
    let mut findings = Vec::new();
    let mut process = |id: String, kind: &str, bytes: Vec<u8>| -> Result<(), StoreError> {
        let derived = ObjectId::from_stored(id.clone())
            .ok_or_else(|| {
                StoreError::InvalidWorkProjection("invalid embedded document record id".into())
            })
            .and_then(|id| derive_bytes(kind, &id, &bytes, true));
        match derived {
            Ok(derived) => {
                rows.members.extend(derived.members);
                rows.identities.extend(derived.identities);
                rows.activity_owners.extend(derived.activity_owners);
                rows.activity_witnesses.extend(derived.activity_witnesses);
                rows.origin_decisions.extend(derived.origin_decisions);
            }
            Err(StoreError::Sqlite(error)) => return Err(error.into()),
            Err(error) => findings.push(crate::storage::decode_failure_label(
                format!("work_task_sync_document_members:underivable:{id}"),
                &error,
            )),
        }
        Ok(())
    };
    if let Some(inventory) = inventory {
        use crate::storage::doctor::json_wire;

        let mut candidates: Vec<(&str, &str)> = Vec::new();
        for kind in [
            ORIGIN_KIND,
            SHARED_VERSION_KIND,
            IMPORT_PLANNING_KIND,
            EVENT_KIND,
        ] {
            for id in inventory.ids_by_kind(kind) {
                candidates.push((id.as_str(), kind));
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(b.0));
        if !candidates.is_empty() {
            let mut lookup =
                connection.prepare("SELECT canonical_json FROM objects WHERE object_id=?1")?;
            let mut sql_event_match = connection.prepare(
                "SELECT EXISTS(SELECT 1 FROM objects
                 WHERE object_id=?1 AND json_valid(canonical_json)
                   AND (json_type(canonical_json,'$.transition.checkpoint')='object'
                        OR json_extract(canonical_json,'$.transition.transition') IN ('delta_prepared','planning_successor_prepared')))",
            )?;
            for (id, kind) in candidates {
                let bytes: Vec<u8> = lookup.query_row([id], |row| row.get(0))?;
                if kind == EVENT_KIND {
                    let matched = if !json_wire::depth_within_sqlite_limit(&bytes)
                        || json_wire::has_ambiguous_json_escape_or_nul(&bytes)
                        || serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err()
                    {
                        sql_event_match.query_row([id], |row| row.get::<_, bool>(0))?
                    } else {
                        match (
                            json_wire::first_path_raw_slice(&bytes, &["transition", "checkpoint"]),
                            json_wire::first_path_raw_slice(&bytes, &["transition", "transition"]),
                        ) {
                            (Ok(cp_raw), Ok(tr_raw)) => {
                                let is_checkpoint = cp_raw.is_some_and(|raw| raw.starts_with(b"{"));
                                let is_prepared = tr_raw
                                    .and_then(|raw| serde_json::from_slice::<String>(raw).ok())
                                    .is_some_and(|val| {
                                        matches!(
                                            val.as_str(),
                                            "delta_prepared" | "planning_successor_prepared"
                                        )
                                    });
                                is_checkpoint || is_prepared
                            }
                            _ => sql_event_match.query_row([id], |row| row.get::<_, bool>(0))?,
                        }
                    };
                    if !matched {
                        continue;
                    }
                }
                process(id.to_owned(), kind, bytes)?;
            }
        }
    } else {
        let mut statement = connection.prepare(
            "SELECT object_id,object_kind,canonical_json FROM objects
            WHERE object_kind IN (?1,?2,?3)
               OR (object_kind=?4 AND json_valid(canonical_json)
                   AND (json_type(canonical_json,'$.transition.checkpoint')='object'
                        OR json_extract(canonical_json,'$.transition.transition') IN ('delta_prepared','planning_successor_prepared')))
            ORDER BY object_id",
        )?;
        let mut records = statement.query(params![
            ORIGIN_KIND,
            SHARED_VERSION_KIND,
            IMPORT_PLANNING_KIND,
            EVENT_KIND
        ])?;
        while let Some(record) = records.next()? {
            let id: String = record.get(0)?;
            let kind: String = record.get(1)?;
            let bytes: Vec<u8> = record.get(2)?;
            process(id, &kind, bytes)?;
        }
    }
    Ok((rows, findings))
}

pub(in crate::storage::work) fn rebuild(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    let (rows, findings) = expected(connection, None)?;
    connection.execute("DELETE FROM work_task_sync_origin_decisions", [])?;
    connection.execute("DELETE FROM work_task_sync_activity_witnesses", [])?;
    connection.execute("DELETE FROM work_task_sync_activity_owners", [])?;
    connection.execute("DELETE FROM work_task_sync_shared_identity_members", [])?;
    connection.execute("DELETE FROM work_task_sync_document_members", [])?;
    rows.write(connection)?;
    Ok(findings)
}

pub(in crate::storage::work) fn verify(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let (expected, findings) = expected(connection, inventory)?;
    invalid.extend(findings);
    let members = connection
        .prepare(
            "SELECT record_id,work_id,project_id,member_path,document_json
        FROM work_task_sync_document_members",
        )?
        .query_map([], |row| {
            Ok(Member {
                record: row.get(0)?,
                work: row.get(1)?,
                project: row.get(2)?,
                path: row.get(3)?,
                document: row.get(4)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let identities = connection
        .prepare(
            "SELECT record_id,work_id,family,machine,value,member_path
        FROM work_task_sync_shared_identity_members",
        )?
        .query_map([], |row| {
            Ok(Identity {
                record: row.get(0)?,
                work: row.get(1)?,
                family: row.get(2)?,
                machine: row.get(3)?,
                value: row.get(4)?,
                path: row.get(5)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let activity_owners = connection
        .prepare(
            "SELECT machine,activity_id,project_id,work_id,actor_json
        FROM work_task_sync_activity_owners",
        )?
        .query_map([], |row| {
            Ok(ActivityOwner {
                machine: row.get(0)?,
                activity_id: row.get(1)?,
                project: row.get(2)?,
                work: row.get(3)?,
                actor: row.get(4)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let activity_witnesses = connection
        .prepare(
            "SELECT machine,activity_id,state_revision,event_id,notice_json
        FROM work_task_sync_activity_witnesses",
        )?
        .query_map([], |row| {
            Ok(ActivityWitness {
                machine: row.get(0)?,
                activity_id: row.get(1)?,
                state_revision: row.get(2)?,
                event_id: row.get(3)?,
                notice: row.get(4)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let origin_decisions = connection
        .prepare(
            "SELECT project_id,work_id,decision_id,record_id,decision_index,decision_json
        FROM work_task_sync_origin_decisions",
        )?
        .query_map([], |row| {
            Ok(OriginDecision {
                project: row.get(0)?,
                work: row.get(1)?,
                decision_id: row.get(2)?,
                record: row.get(3)?,
                index: row.get(4)?,
                decision: row.get(5)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    *checked += expected.members.len()
        + members.len()
        + expected.identities.len()
        + identities.len()
        + expected.activity_owners.len()
        + activity_owners.len()
        + expected.activity_witnesses.len()
        + activity_witnesses.len()
        + expected.origin_decisions.len()
        + origin_decisions.len();
    if expected.members != members {
        invalid.push("work_task_sync_document_members:content".into());
    }
    if expected.identities != identities {
        invalid.push("work_task_sync_shared_identity_members:content".into());
    }
    if expected.activity_owners != activity_owners {
        invalid.push("work_task_sync_activity_owners:content".into());
    }
    if expected.activity_witnesses != activity_witnesses {
        invalid.push("work_task_sync_activity_witnesses:content".into());
    }
    if expected.origin_decisions != origin_decisions {
        invalid.push("work_task_sync_origin_decisions:content".into());
    }
    Ok(())
}

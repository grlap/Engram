//! Derived participation index for currently open work items.
//!
//! `work_discovery` and `work_discovery_same_actor` read open-item session and
//! same-actor participation here instead of probing every open item's
//! `objects.canonical_json` payload on every `next` call. Every project-feed
//! append and reopen updates the affected open item in the same transaction, a
//! trigger prunes rows as soon as an item leaves `open`, repair rebuilds the
//! table from canonical objects and feeds, and the doctor compares both.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use super::super::StoreError;
use crate::domain::{
    ActorContext, AssuranceLevel, WorkEvidence, WorkId, WorkObservation, WorkTransition,
};
use crate::{CanonicalObject, ObjectId, RestoredWorkEvidence, WorkEvent};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct OpenParticipationRow {
    project_id: String,
    work_id: String,
    object_id: String,
    object_kind: String,
    family: String,
    project_position: i64,
    session_id: Option<String>,
    actor_id: Option<String>,
    actor_kind: Option<String>,
}

pub(super) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_open_participation (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             object_id TEXT NOT NULL REFERENCES objects(object_id),
             object_kind TEXT NOT NULL,
             family TEXT NOT NULL,
             project_position INTEGER NOT NULL CHECK(project_position > 0),
             session_id TEXT,
             actor_id TEXT,
             actor_kind TEXT,
             PRIMARY KEY(work_id, object_id, family)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_open_participation_session
             ON work_open_participation(project_id, session_id, work_id, project_position DESC)
             WHERE session_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_open_participation_actor
             ON work_open_participation(project_id, actor_id, actor_kind, work_id, project_position DESC)
             WHERE actor_id IS NOT NULL;
         CREATE TRIGGER IF NOT EXISTS work_open_participation_prune_closed
             AFTER UPDATE OF lifecycle ON work_items
             WHEN NEW.lifecycle != 'open'
             BEGIN
                 DELETE FROM work_open_participation WHERE work_id = NEW.work_id;
             END;",
    )?;
    Ok(())
}

/// Records one project-feed append into `work_open_participation` when the
/// target work item is currently open and carries the matching canonical
/// binding (feed `work_id` for handoffs; family binding row for notes,
/// observations, and restored evidence).
pub(super) fn record_on(
    connection: &Connection,
    project: &str,
    position: i64,
    object_kind: &str,
    object: &CanonicalObject,
    feed_work_id: Option<WorkId>,
) -> Result<(), StoreError> {
    let Some(row) = row_from_object(project, position, object_kind, object)? else {
        return Ok(());
    };
    if !matches_binding(connection, &row, feed_work_id)? {
        return Ok(());
    }
    if !work_is_open(connection, project, &row.work_id)? {
        return Ok(());
    }
    insert_row(connection, &row)
}

/// Re-derives participation rows for a single work item that just transitioned
/// back to `open`. Unreadable historical records are skipped here (just as
/// `verify()` excludes them from the derived set while reporting findings to
/// the doctor) so reopen does not fail on unrelated historical corruption.
pub(super) fn sync_work_on(
    connection: &Connection,
    project: &str,
    work_id: WorkId,
) -> Result<(), StoreError> {
    let work_id_str = work_id.0.to_string();
    connection.execute(
        "DELETE FROM work_open_participation WHERE work_id = ?1",
        [&work_id_str],
    )?;
    let (rows, _findings) = derive(connection, Some((project, &work_id_str)))?;
    for row in rows {
        insert_row(connection, &row)?;
    }
    Ok(())
}

/// Rebuilds `work_open_participation` from canonical objects and feeds for all
/// currently open work items.
pub(super) fn rebuild(connection: &Connection) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_open_participation", [])?;
    let (rows, findings) = derive(connection, None)?;
    let mut statement = connection.prepare(
        "INSERT INTO work_open_participation (
             project_id, work_id, object_id, object_kind, family,
             project_position, session_id, actor_id, actor_kind
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for row in rows {
        statement.execute(params![
            row.project_id,
            row.work_id,
            row.object_id,
            row.object_kind,
            row.family,
            row.project_position,
            row.session_id,
            row.actor_id,
            row.actor_kind,
        ])?;
    }
    Ok(findings)
}

/// Compares stored `work_open_participation` rows with the canonical open-item
/// participation derived from objects and feeds.
pub(super) fn verify(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let (expected, findings) = derive(connection, None)?;
    invalid.extend(findings);
    let actual = connection
        .prepare(
            "SELECT project_id, work_id, object_id, object_kind, family,
                    project_position, session_id, actor_id, actor_kind
             FROM work_open_participation",
        )?
        .query_map([], |row| {
            Ok(OpenParticipationRow {
                project_id: row.get(0)?,
                work_id: row.get(1)?,
                object_id: row.get(2)?,
                object_kind: row.get(3)?,
                family: row.get(4)?,
                project_position: row.get(5)?,
                session_id: row.get(6)?,
                actor_id: row.get(7)?,
                actor_kind: row.get(8)?,
            })
        })?
        .collect::<Result<BTreeSet<_>, _>>()?;
    *checked += expected.union(&actual).count();
    for row in expected.symmetric_difference(&actual) {
        invalid.push(format!(
            "work_open_participation:{}:{}:{}:{}",
            row.project_id, row.work_id, row.family, row.object_id
        ));
    }
    Ok(())
}

fn matches_binding(
    connection: &Connection,
    row: &OpenParticipationRow,
    feed_work_id: Option<WorkId>,
) -> Result<bool, StoreError> {
    match row.family.as_str() {
        "handoff" => Ok(feed_work_id.is_some_and(|id| id.0.to_string() == row.work_id)),
        "run" => Ok(connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_run_evidence
                 WHERE evidence_id = ?1 AND work_id = ?2
             )",
            params![row.object_id, row.work_id],
            |r| r.get::<_, bool>(0),
        )?),
        "restored" => Ok(connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_restored_evidence
                 WHERE evidence_id = ?1 AND work_id = ?2
             )",
            params![row.object_id, row.work_id],
            |r| r.get::<_, bool>(0),
        )?),
        "observation" => Ok(connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_observations
                 WHERE observation_id = ?1 AND work_id = ?2
             )",
            params![row.object_id, row.work_id],
            |r| r.get::<_, bool>(0),
        )?),
        _ => Ok(false),
    }
}

fn work_is_open(connection: &Connection, project: &str, work_id: &str) -> Result<bool, StoreError> {
    Ok(connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_items
             WHERE work_id = ?1 AND project_id = ?2 AND lifecycle = 'open'
         )",
        params![work_id, project],
        |row| row.get::<_, bool>(0),
    )?)
}

fn insert_row(connection: &Connection, row: &OpenParticipationRow) -> Result<(), StoreError> {
    connection.execute(
        "INSERT OR REPLACE INTO work_open_participation (
             project_id, work_id, object_id, object_kind, family,
             project_position, session_id, actor_id, actor_kind
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            row.project_id,
            row.work_id,
            row.object_id,
            row.object_kind,
            row.family,
            row.project_position,
            row.session_id,
            row.actor_id,
            row.actor_kind,
        ],
    )?;
    Ok(())
}

fn classify_actor(actor: &ActorContext) -> (Option<String>, Option<String>, Option<String>) {
    let session_id = actor.session_id.as_ref().map(|session| session.0.clone());
    let (actor_id, actor_kind) = if actor.assurance == AssuranceLevel::Asserted
        && session_id.is_some()
        && !actor.actor_defaulted()
    {
        (Some(actor.actor_id.clone()), Some(actor.actor_kind.clone()))
    } else {
        (None, None)
    };
    (session_id, actor_id, actor_kind)
}

fn row_from_object(
    project: &str,
    position: i64,
    object_kind: &str,
    object: &CanonicalObject,
) -> Result<Option<OpenParticipationRow>, StoreError> {
    match object_kind {
        "work_evidence" => {
            let evidence: WorkEvidence = object.decode()?;
            let (session_id, actor_id, actor_kind) = classify_actor(&evidence.actor);
            if session_id.is_none() && actor_id.is_none() {
                return Ok(None);
            }
            Ok(Some(OpenParticipationRow {
                project_id: project.to_owned(),
                work_id: evidence.work_id.0.to_string(),
                object_id: object.key().as_str().to_owned(),
                object_kind: object_kind.to_owned(),
                family: "run".to_owned(),
                project_position: position,
                session_id,
                actor_id,
                actor_kind,
            }))
        }
        "work_observation" => {
            let observation: WorkObservation = object.decode()?;
            let (session_id, actor_id, actor_kind) = classify_actor(&observation.actor);
            if session_id.is_none() && actor_id.is_none() {
                return Ok(None);
            }
            Ok(Some(OpenParticipationRow {
                project_id: project.to_owned(),
                work_id: observation.work_id.0.to_string(),
                object_id: object.key().as_str().to_owned(),
                object_kind: object_kind.to_owned(),
                family: "observation".to_owned(),
                project_position: position,
                session_id,
                actor_id,
                actor_kind,
            }))
        }
        "work_restored_evidence" => {
            let restored: RestoredWorkEvidence = object.decode()?;
            let (session_id, actor_id, actor_kind) = classify_actor(&restored.actor);
            if session_id.is_none() && actor_id.is_none() {
                return Ok(None);
            }
            Ok(Some(OpenParticipationRow {
                project_id: project.to_owned(),
                work_id: restored.work_id.0.to_string(),
                object_id: object.key().as_str().to_owned(),
                object_kind: object_kind.to_owned(),
                family: "restored".to_owned(),
                project_position: position,
                session_id,
                actor_id,
                actor_kind,
            }))
        }
        "work_event" => {
            // Fast prefilter before deserializing every non-handoff WorkEvent.
            if !object
                .bytes()
                .windows(b"handoff_offered".len())
                .any(|window| window == b"handoff_offered")
            {
                return Ok(None);
            }
            let event: WorkEvent = object.decode()?;
            if !matches!(event.transition, WorkTransition::HandoffOffered { .. }) {
                return Ok(None);
            }
            let Some(offer) = event.handoff_offer else {
                return Ok(None);
            };
            Ok(Some(OpenParticipationRow {
                project_id: project.to_owned(),
                work_id: event.work_id.0.to_string(),
                object_id: object.key().as_str().to_owned(),
                object_kind: object_kind.to_owned(),
                family: "handoff".to_owned(),
                project_position: position,
                session_id: Some(offer.to.0),
                actor_id: None,
                actor_kind: None,
            }))
        }
        _ => Ok(None),
    }
}

fn derive(
    connection: &Connection,
    single_work: Option<(&str, &str)>,
) -> Result<(BTreeSet<OpenParticipationRow>, Vec<String>), StoreError> {
    let mut rows = BTreeSet::new();
    let mut findings = Vec::new();
    let work_filter = if single_work.is_some() {
        "AND item.project_id = ?1 AND item.work_id = ?2"
    } else {
        ""
    };
    let notes_sql = format!(
        "WITH candidates AS (
             SELECT item.project_id, item.work_id
             FROM work_items item
             WHERE item.lifecycle = 'open' {work_filter}
         ), bindings AS (
             SELECT c.project_id, c.work_id, evidence.evidence_id AS object_id, 'run' AS family
             FROM candidates c
             JOIN work_run_evidence evidence ON evidence.work_id = c.work_id
             UNION ALL
             SELECT c.project_id, c.work_id, evidence.evidence_id AS object_id, 'restored' AS family
             FROM candidates c
             JOIN work_restored_evidence evidence ON evidence.work_id = c.work_id
             UNION ALL
             SELECT c.project_id, c.work_id, obs.observation_id AS object_id, 'observation' AS family
             FROM candidates c
             JOIN work_observations obs ON obs.work_id = c.work_id
         )
         SELECT b.project_id, b.work_id, entry.position, entry.object_kind,
                b.family, b.object_id, object.canonical_json
         FROM bindings b
         JOIN work_feed_entries entry
             ON entry.feed_kind = 'project'
            AND entry.feed_id = b.project_id
            AND entry.object_id = b.object_id
         JOIN objects object ON object.object_id = b.object_id
         WHERE entry.object_kind IN ('work_evidence', 'work_observation', 'work_restored_evidence')"
    );
    collect_derived(
        connection,
        &notes_sql,
        single_work,
        &mut rows,
        &mut findings,
    )?;

    let handoffs_sql = format!(
        "SELECT item.project_id, item.work_id, entry.position, entry.object_kind,
                'handoff' AS family, entry.object_id, object.canonical_json
         FROM work_items item
         JOIN work_feed_entries entry
             ON entry.feed_kind = 'project'
            AND entry.feed_id = item.project_id
            AND entry.work_id = item.work_id
            AND entry.work_id IS NOT NULL
            AND entry.object_kind = 'work_event'
         JOIN objects object ON object.object_id = entry.object_id
         WHERE item.lifecycle = 'open' {work_filter}
           AND CASE WHEN json_valid(object.canonical_json)
                    THEN json_extract(object.canonical_json, '$.transition.kind') = 'handoff_offered'
                    ELSE 1 END"
    );
    collect_derived(
        connection,
        &handoffs_sql,
        single_work,
        &mut rows,
        &mut findings,
    )?;
    Ok((rows, findings))
}

fn collect_derived(
    connection: &Connection,
    sql: &str,
    single_work: Option<(&str, &str)>,
    out: &mut BTreeSet<OpenParticipationRow>,
    findings: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut statement = connection.prepare(sql)?;
    let mut query_rows = match single_work {
        Some((project, work_id)) => statement.query(params![project, work_id])?,
        None => statement.query([])?,
    };
    while let Some(row) = query_rows.next()? {
        let project_id: String = row.get(0)?;
        let work_id: String = row.get(1)?;
        let position: i64 = row.get(2)?;
        let object_kind: String = row.get(3)?;
        let expected_family: String = row.get(4)?;
        let stored_id: String = row.get(5)?;
        let bytes: Vec<u8> = row.get(6)?;
        let Some(object_id) = ObjectId::from_stored(stored_id.clone()) else {
            findings.push(format!("work_open_participation:{stored_id}:invalid_id"));
            continue;
        };
        let object = match CanonicalObject::stored(&object_id, bytes) {
            Ok(object) => object,
            Err(error) => {
                findings.push(crate::storage::decode_failure_label(
                    format!("work_open_participation:{stored_id}"),
                    &error,
                ));
                continue;
            }
        };
        if expected_family == "handoff"
            && let Err(error) = serde_json::from_slice::<serde::de::IgnoredAny>(object.bytes())
        {
            findings.push(crate::storage::decode_failure_label(
                format!("work_open_participation:{stored_id}"),
                &StoreError::Json(error),
            ));
            continue;
        }
        match row_from_object(&project_id, position, &object_kind, &object) {
            Ok(Some(derived))
                if derived.work_id == work_id && derived.family == expected_family =>
            {
                out.insert(derived);
            }
            Ok(Some(_)) => {
                findings.push(format!(
                    "work_open_participation:{stored_id}:work_binding_mismatch"
                ));
            }
            Ok(None) => {}
            Err(error) => {
                findings.push(crate::storage::decode_failure_label(
                    format!("work_open_participation:{stored_id}"),
                    &error,
                ));
            }
        }
    }
    Ok(())
}

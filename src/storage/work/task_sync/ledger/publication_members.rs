//! Native disclosure witnesses from a confirmed output's keyed predecessor chain.

use super::{Connection, Ledger, ObjectId, StoreError, Transition, require, view};
use crate::{
    CanonicalObject, WorkId, WorkItem,
    task_sync::{
        TaskDocument,
        delta::{
            BootstrapMember, BootstrapMembers, CheckpointSeed, DeltaBasis, PreparedExportAnchor,
            PreparedExportBasis,
        },
        ledger::{Binding, EVENT_KIND, Event, OutgoingReconciliation, PublicationObservation},
    },
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Sparse disclosure witness extracted from a confirmed outgoing publication.
/// Carries only shared notes and activity echoes needed by
/// `shared::retained_for_capture_with_notes`, omitting planning text and
/// decisions; tasks with neither notes nor activity store no row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(in crate::storage::work::task_sync) struct PublishedDisclosureWitness {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<crate::task_sync::notes::SharedNote>,
    #[serde(
        default,
        skip_serializing_if = "crate::task_sync::activity::ActivityMap::is_empty"
    )]
    pub activity: crate::task_sync::activity::ActivityMap,
}

impl PublishedDisclosureWitness {
    pub(super) fn from_document(doc: &TaskDocument) -> Option<Self> {
        if doc.notes.is_empty() && doc.activity.is_empty() {
            return None;
        }
        Some(Self {
            notes: doc.notes.clone(),
            activity: doc.activity.clone(),
        })
    }

    fn encode_document(doc: &TaskDocument) -> Result<Option<Vec<u8>>, StoreError> {
        Self::from_document(doc)
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()
            .map_err(StoreError::from)
    }
}

pub(super) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_confirmed_publication_heads (
             binding_id TEXT PRIMARY KEY REFERENCES objects(object_id) ON DELETE CASCADE,
             outcome_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             prepared_id TEXT REFERENCES objects(object_id) ON DELETE CASCADE
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_confirmed_task_publications (
             binding_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             work_id TEXT NOT NULL,
             witness_json BLOB NOT NULL,
             PRIMARY KEY(binding_id, work_id)
         ) STRICT, WITHOUT ROWID;",
    )?;
    Ok(())
}

fn latest_confirmed_outcome_on(
    connection: &Connection,
    binding_id: &ObjectId,
) -> Result<Option<ObjectId>, StoreError> {
    let outcome: Option<String> = connection
        .query_row(
            "SELECT object_id FROM objects INDEXED BY objects_task_sync_exchange_outgoing_completed
             WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)
               AND json_extract(canonical_json,'$.transition.transition')='push_observed'
               AND json_extract(canonical_json,'$.transition.observation.outcome')='confirmed'
               AND json_extract(canonical_json,'$.binding')=?1
             ORDER BY json_extract(canonical_json,'$.sequence') DESC LIMIT 1",
            [binding_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    outcome
        .map(|raw| {
            ObjectId::from_stored(raw)
                .ok_or_else(|| super::super::invalid("invalid publication outcome identity"))
        })
        .transpose()
}

fn canonical_member_witness_bytes(
    connection: &Connection,
    record: &ObjectId,
    project_id: &crate::ProjectId,
    work_id: WorkId,
    budget: &mut view::read::ReadBudget,
) -> Result<Option<Vec<u8>>, StoreError> {
    let kind: String = connection.query_row(
        "SELECT object_kind FROM objects WHERE object_id=?1",
        [record.as_str()],
        |row| row.get(0),
    )?;
    let value: serde_json::Value = view::read::object(connection, record, &kind, budget)?;
    let object = CanonicalObject::identified(record, &value)?;
    let mut canonical =
        super::super::closure::documents::canonical_members(&kind, &object, project_id)?;
    match canonical.remove(&work_id) {
        Some(doc) => PublishedDisclosureWitness::encode_document(&doc),
        None => Ok(None),
    }
}

fn build_chain_witnesses_on(
    connection: &Connection,
    binding_id: &ObjectId,
    binding: &Binding,
    mut basis: PreparedExportBasis,
    delta_tail: &[(WorkId, Option<TaskDocument>)],
    budget: &mut view::read::ReadBudget,
) -> Result<BTreeMap<WorkId, Vec<u8>>, StoreError> {
    let mut visited = BTreeSet::new();
    let mut layers: Vec<BTreeMap<WorkId, Option<Vec<u8>>>> = Vec::new();
    let bootstrap_members: Option<BTreeMap<WorkId, Vec<u8>>>;
    loop {
        let record = match &basis.anchor {
            PreparedExportAnchor::Prepared { event } => event.clone(),
            PreparedExportAnchor::Bootstrap { checkpoint } => checkpoint.clone(),
        };
        require(
            visited.len() < super::MAX_RECORDS && visited.insert(record.clone()),
            "publication membership chain is cyclic or exceeds supported bound",
        )?;
        match basis.anchor {
            PreparedExportAnchor::Prepared { .. } => {
                let checked =
                    view::read::operation_on(connection, binding_id, binding, &record, budget)?;
                let mut next_basis: Option<PreparedExportBasis> = None;
                let mut layer = BTreeMap::new();
                for (_, retained) in &checked.events {
                    if let Transition::DeltaPrepared { intent, payload } = &retained.transition {
                        let DeltaBasis::Outgoing { export_before, .. } = &intent.basis else {
                            return Err(super::super::invalid(
                                "publication predecessor is not outgoing",
                            ));
                        };
                        next_basis = Some(*export_before.clone());
                        for (work_id, doc) in &payload.documents {
                            let bytes = doc
                                .as_ref()
                                .map(PublishedDisclosureWitness::encode_document)
                                .transpose()?
                                .flatten();
                            layer.insert(*work_id, bytes);
                        }
                    }
                    if let Transition::OutgoingReconciled { reconciliation, .. } =
                        &retained.transition
                        && let OutgoingReconciliation::DeltaResolved { payload, .. } =
                            reconciliation.as_ref()
                    {
                        for (work_id, doc) in &payload.documents {
                            let bytes = doc
                                .as_ref()
                                .map(PublishedDisclosureWitness::encode_document)
                                .transpose()?
                                .flatten();
                            layer.insert(*work_id, bytes);
                        }
                    }
                }
                let Some(export_before) = next_basis else {
                    return Err(super::super::invalid(
                        "publication predecessor is not a delta preparation",
                    ));
                };
                layers.push(layer);
                basis = export_before;
            }
            PreparedExportAnchor::Bootstrap { .. } => {
                let event: Event = view::read::object(connection, &record, EVENT_KIND, budget)?;
                let Transition::CustodyCheckpoint { checkpoint } = event.transition else {
                    return Err(super::super::invalid("publication bootstrap is missing"));
                };
                let Some(CheckpointSeed::PreparedExport { members, .. }) = checkpoint.seed else {
                    return Err(super::super::invalid("publication bootstrap role differs"));
                };
                let BootstrapMembers::Captured { members } = members else {
                    return Err(super::super::invalid(
                        "publication bootstrap lacks captured membership",
                    ));
                };
                let mut base = BTreeMap::new();
                for (work_id, member) in members {
                    let bytes = match member {
                        BootstrapMember::Document { task } => {
                            PublishedDisclosureWitness::encode_document(&task)?
                        }
                        BootstrapMember::Canonical { member } => canonical_member_witness_bytes(
                            connection,
                            &member.record_id,
                            &binding.project,
                            work_id,
                            budget,
                        )?,
                    };
                    if let Some(bytes) = bytes {
                        base.insert(work_id, bytes);
                    }
                }
                bootstrap_members = Some(base);
                break;
            }
        }
    }
    let mut merged = bootstrap_members.unwrap_or_default();
    for layer in layers.into_iter().rev() {
        for (work_id, bytes) in layer {
            if let Some(bytes) = bytes {
                merged.insert(work_id, bytes);
            } else {
                merged.remove(&work_id);
            }
        }
    }
    for (work_id, doc) in delta_tail {
        let bytes = doc
            .as_ref()
            .map(PublishedDisclosureWitness::encode_document)
            .transpose()?
            .flatten();
        if let Some(bytes) = bytes {
            merged.insert(*work_id, bytes);
        } else {
            merged.remove(work_id);
        }
    }
    Ok(merged)
}

/// Transactionally synchronizes the rebuildable confirmed-publication projection
/// for `binding_id` in O(changed tasks in the latest confirmed delta) on the
/// steady-state chain, avoiding predecessor-chain walks on every task capture.
pub(super) fn sync_binding_on(
    connection: &Connection,
    binding_id: &ObjectId,
) -> Result<(), StoreError> {
    let Some(outcome_id) = latest_confirmed_outcome_on(connection, binding_id)? else {
        connection.execute(
            "DELETE FROM work_task_sync_confirmed_task_publications WHERE binding_id = ?1",
            [binding_id.as_str()],
        )?;
        connection.execute(
            "DELETE FROM work_task_sync_confirmed_publication_heads WHERE binding_id = ?1",
            [binding_id.as_str()],
        )?;
        return Ok(());
    };
    let existing: Option<(String, Option<String>)> = connection
        .query_row(
            "SELECT outcome_id, prepared_id
             FROM work_task_sync_confirmed_publication_heads
             WHERE binding_id = ?1",
            [binding_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if existing
        .as_ref()
        .is_some_and(|(cur_outcome, _)| cur_outcome == outcome_id.as_str())
    {
        return Ok(());
    }
    let existing_prepared = existing.and_then(|(_, p)| p);
    let mut budget = view::read::ReadBudget::default();
    let binding = view::read::binding_on(connection, binding_id, &mut budget)?;
    let event: Event = view::read::object(connection, &outcome_id, EVENT_KIND, &mut budget)?;
    let Transition::PushObserved {
        prepared,
        observation: PublicationObservation::Confirmed { .. },
    } = &event.transition
    else {
        return Err(super::super::invalid(
            "publication witness is not confirmed",
        ));
    };
    let checked =
        view::read::operation_on(connection, binding_id, &binding, prepared, &mut budget)?;
    require(
        checked.progress.completed.as_ref() == Some(&outcome_id),
        "publication witness differs from canonical completion",
    )?;
    let mut delta_basis: Option<PreparedExportBasis> = None;
    let mut delta_changes: Vec<(WorkId, Option<TaskDocument>)> = Vec::new();
    for (_, retained) in &checked.events {
        if let Transition::DeltaPrepared { intent, payload } = &retained.transition {
            let DeltaBasis::Outgoing { export_before, .. } = &intent.basis else {
                return Err(super::super::invalid(
                    "confirmed publication is not outgoing",
                ));
            };
            delta_basis = Some(*export_before.clone());
            for (work_id, doc) in &payload.documents {
                delta_changes.push((*work_id, doc.clone()));
            }
        }
        if let Transition::OutgoingReconciled { reconciliation, .. } = &retained.transition
            && let OutgoingReconciliation::DeltaResolved { payload, .. } = reconciliation.as_ref()
        {
            for (work_id, doc) in &payload.documents {
                delta_changes.push((*work_id, doc.clone()));
            }
        }
    }
    if let Some(basis) = delta_basis {
        let incremental_match = matches!(
            &basis.anchor,
            PreparedExportAnchor::Prepared { event }
                if existing_prepared.as_deref() == Some(event.as_str())
        );
        if incremental_match {
            let mut upsert = connection.prepare_cached(
                "INSERT INTO work_task_sync_confirmed_task_publications
                     (binding_id, work_id, witness_json)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(binding_id, work_id) DO UPDATE SET
                     witness_json = excluded.witness_json",
            )?;
            let mut remove = connection.prepare_cached(
                "DELETE FROM work_task_sync_confirmed_task_publications
                 WHERE binding_id = ?1 AND work_id = ?2",
            )?;
            for (work_id, doc) in &delta_changes {
                let bytes = doc
                    .as_ref()
                    .map(PublishedDisclosureWitness::encode_document)
                    .transpose()?
                    .flatten();
                if let Some(bytes) = bytes {
                    upsert.execute(params![binding_id.as_str(), work_id.0.to_string(), bytes])?;
                } else {
                    remove.execute(params![binding_id.as_str(), work_id.0.to_string()])?;
                }
            }
        } else {
            let merged = build_chain_witnesses_on(
                connection,
                binding_id,
                &binding,
                basis,
                &delta_changes,
                &mut budget,
            )?;
            connection.execute(
                "DELETE FROM work_task_sync_confirmed_task_publications WHERE binding_id = ?1",
                [binding_id.as_str()],
            )?;
            let mut insert = connection.prepare_cached(
                "INSERT INTO work_task_sync_confirmed_task_publications
                     (binding_id, work_id, witness_json)
                 VALUES (?1, ?2, ?3)",
            )?;
            for (work_id, bytes) in merged {
                insert.execute(params![binding_id.as_str(), work_id.0.to_string(), bytes])?;
            }
        }
        connection.execute(
            "INSERT INTO work_task_sync_confirmed_publication_heads
                 (binding_id, outcome_id, prepared_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(binding_id) DO UPDATE SET
                 outcome_id = excluded.outcome_id,
                 prepared_id = excluded.prepared_id",
            params![binding_id.as_str(), outcome_id.as_str(), prepared.as_str()],
        )?;
    } else {
        connection.execute(
            "DELETE FROM work_task_sync_confirmed_task_publications WHERE binding_id = ?1",
            [binding_id.as_str()],
        )?;
        connection.execute(
            "INSERT INTO work_task_sync_confirmed_publication_heads
                 (binding_id, outcome_id, prepared_id)
             VALUES (?1, ?2, NULL)
             ON CONFLICT(binding_id) DO UPDATE SET
                 outcome_id = excluded.outcome_id,
                 prepared_id = NULL",
            params![binding_id.as_str(), outcome_id.as_str()],
        )?;
    }
    Ok(())
}

pub(super) fn rebuild_all(connection: &Connection, ledger: &Ledger) -> Result<(), StoreError> {
    connection.execute("DELETE FROM work_task_sync_confirmed_task_publications", [])?;
    connection.execute("DELETE FROM work_task_sync_confirmed_publication_heads", [])?;
    for id in ledger.bindings.keys() {
        sync_binding_on(connection, id)?;
    }
    Ok(())
}

pub(super) fn verify_all(connection: &Connection, ledger: &Ledger) -> Result<(), StoreError> {
    let mut expected_heads: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    let mut expected_rows: BTreeMap<(String, String), Vec<u8>> = BTreeMap::new();
    for (id, binding) in &ledger.bindings {
        let mut budget = view::read::ReadBudget::default();
        let latest = ledger
            .events
            .iter()
            .filter(|(_, event)| {
                &event.binding == id
                    && matches!(
                        event.transition,
                        Transition::PushObserved {
                            observation: PublicationObservation::Confirmed { .. },
                            ..
                        }
                    )
            })
            .max_by_key(|(_, event)| event.sequence);
        let Some((outcome_id, outcome_event)) = latest else {
            continue;
        };
        let Transition::PushObserved { prepared, .. } = &outcome_event.transition else {
            continue;
        };
        let checked = view::read::operation_on(connection, id, binding, prepared, &mut budget)?;
        let mut delta_basis: Option<PreparedExportBasis> = None;
        let mut delta_changes: Vec<(WorkId, Option<TaskDocument>)> = Vec::new();
        for (_, retained) in &checked.events {
            if let Transition::DeltaPrepared { intent, payload } = &retained.transition {
                let DeltaBasis::Outgoing { export_before, .. } = &intent.basis else {
                    return Err(super::super::invalid(
                        "confirmed publication is not outgoing",
                    ));
                };
                delta_basis = Some(*export_before.clone());
                for (work_id, doc) in &payload.documents {
                    delta_changes.push((*work_id, doc.clone()));
                }
            }
            if let Transition::OutgoingReconciled { reconciliation, .. } = &retained.transition
                && let OutgoingReconciliation::DeltaResolved { payload, .. } =
                    reconciliation.as_ref()
            {
                for (work_id, doc) in &payload.documents {
                    delta_changes.push((*work_id, doc.clone()));
                }
            }
        }
        if let Some(basis) = delta_basis {
            expected_heads.insert(
                id.as_str().to_owned(),
                (
                    outcome_id.as_str().to_owned(),
                    Some(prepared.as_str().to_owned()),
                ),
            );
            let merged = build_chain_witnesses_on(
                connection,
                id,
                binding,
                basis,
                &delta_changes,
                &mut budget,
            )?;
            for (work_id, bytes) in merged {
                expected_rows.insert((id.as_str().to_owned(), work_id.0.to_string()), bytes);
            }
        } else {
            expected_heads.insert(
                id.as_str().to_owned(),
                (outcome_id.as_str().to_owned(), None),
            );
        }
    }
    let actual_heads: BTreeMap<String, (String, Option<String>)> = connection
        .prepare(
            "SELECT binding_id, outcome_id, prepared_id
             FROM work_task_sync_confirmed_publication_heads",
        )?
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<Result<_, _>>()?;
    require(
        actual_heads == expected_heads,
        "confirmed publication head projection differs; repair projections explicitly",
    )?;
    let actual_rows: BTreeMap<(String, String), Vec<u8>> = connection
        .prepare(
            "SELECT binding_id, work_id, witness_json
             FROM work_task_sync_confirmed_task_publications",
        )?
        .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    require(
        actual_rows == expected_rows,
        "confirmed publication task projection differs; repair projections explicitly",
    )
}

pub(in crate::storage::work::task_sync) fn read_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Vec<PublishedDisclosureWitness>, StoreError> {
    let mut witnesses = Vec::new();
    let mut budget = view::read::ReadBudget::default();
    let work_id_str = item.work_id.0.to_string();
    let mut head_stmt = connection.prepare_cached(
        "SELECT outcome_id, prepared_id
         FROM work_task_sync_confirmed_publication_heads
         WHERE binding_id = ?1",
    )?;
    let mut task_stmt = connection.prepare_cached(
        "SELECT witness_json
         FROM work_task_sync_confirmed_task_publications
         WHERE binding_id = ?1 AND work_id = ?2",
    )?;
    for id in view::select::bindings(
        connection,
        view::select::Bindings::Project(&item.project_id),
    )? {
        let head: Option<(String, Option<String>)> = head_stmt
            .query_row([id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((outcome_raw, prepared_raw)) = head else {
            continue;
        };
        if prepared_raw.is_some() {
            let projected: Option<Vec<u8>> = task_stmt
                .query_row(params![id.as_str(), work_id_str.as_str()], |row| row.get(0))
                .optional()?;
            #[cfg(test)]
            super::super::super::cost::sql("confirmed_task_publication_lookup", &task_stmt);
            if let Some(bytes) = projected {
                let witness: PublishedDisclosureWitness = serde_json::from_slice(&bytes)?;
                witnesses.push(witness);
            }
            continue;
        }
        let outcome = ObjectId::from_stored(outcome_raw)
            .ok_or_else(|| super::super::invalid("invalid publication outcome identity"))?;
        let binding = view::read::binding_on(connection, &id, &mut budget)?;
        let event: Event = view::read::object(connection, &outcome, EVENT_KIND, &mut budget)?;
        let Transition::PushObserved {
            prepared,
            observation: PublicationObservation::Confirmed { .. },
        } = &event.transition
        else {
            return Err(super::super::invalid(
                "publication witness is not confirmed",
            ));
        };
        let checked = view::read::operation_on(connection, &id, &binding, prepared, &mut budget)?;
        require(
            checked.progress.completed.as_ref() == Some(&outcome),
            "publication witness differs from canonical completion",
        )?;
        if let Some(intent) = checked.progress_intent()
            && let Some(document) = super::super::origin::published_snapshot_member(
                connection,
                &id,
                &binding,
                &intent.commit,
                item.work_id,
            )?
            && let Some(witness) = PublishedDisclosureWitness::from_document(&document)
        {
            witnesses.push(witness);
        }
    }
    Ok(witnesses)
}

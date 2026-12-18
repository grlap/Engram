//! Work-feed membership and ordering checks.

use super::{
    CanonicalObject, Connection, EnvironmentEvidence, ExecutionObservation, HashMap, HashSet,
    MemoryAssertionEvent, MemoryVersion, NamedRootBindingEvent, NamedRootBindingKind, ObjectId,
    ObligationAudit, OptionalExtension, RestoredWorkEvidence, SCHEMA_VERSION, StoreError,
    VerificationEvidence, WorkCheckpoint, WorkEvent, WorkEvidence, WorkId, WorkObligation,
    WorkObligationResolutionEvent, WorkRunId, expected_environment_projection,
    expected_verification_projection, load_typed_work_object, params,
};

enum CachedFeedObject {
    InvalidBase,
    WorkEventDecodeFailed,
    RemoteProblem(String),
    SharedDisposalInvalid {
        work_id: Option<String>,
    },
    UnsupportedOrUnbound {
        work_event_work_id: Option<String>,
    },
    Valid {
        work_event_work_id: Option<String>,
        expected: HashSet<String>,
    },
}

#[allow(
    clippy::too_many_lines,
    reason = "feed verification validates every work feed object kind against cached per-object results"
)]
pub(in crate::storage::work) fn verify_work_feed_integrity(
    connection: &Connection,
    work_items: &HashMap<String, serde_json::Value>,
    obligations: &mut ObligationAudit<'_>,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut actual_occurrences: HashMap<String, HashSet<String>> = HashMap::new();
    // Raw (feed_kind, feed_id) pairs with multiplicity for every object whose
    // canonical kind is memory_version, memory_assertion_event, or
    // remote_verification_association (regardless of corrupted entry_kind).
    let mut raw_occurrences: Option<HashMap<String, Vec<(String, String)>>> =
        inventory.map(|_| HashMap::new());
    let mut expected_occurrences: HashMap<String, HashSet<String>> = HashMap::new();
    let mut feed_sequences: HashMap<String, Vec<String>> = HashMap::new();
    let mut duplicate_positions: HashSet<(String, i64)> = HashSet::new();
    let mut unadmitted_run_set: HashSet<String> = HashSet::new();

    // Pass 1: covering-index scan of work_feed_entries (no join to objects) to
    // populate actual feed membership, sequences, duplicates, and the set of
    // runs containing unadmitted execution observations.
    {
        let mut scan_statement = connection.prepare(
            "SELECT feed_kind, feed_id, position, object_kind, object_id
             FROM work_feed_entries
             ORDER BY feed_kind, feed_id, position",
        )?;
        let scan_rows = scan_statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in scan_rows {
            let (feed_kind, feed_id, position, entry_kind, stored_hash) = row?;
            let feed_key = format!("{feed_kind}:{feed_id}");
            feed_sequences
                .entry(feed_key.clone())
                .or_default()
                .push(stored_hash.clone());
            if let (Some(inv), Some(raw_map)) = (inventory, raw_occurrences.as_mut())
                && inv.raw_occurrence_watch_ids.contains(&stored_hash)
            {
                raw_map
                    .entry(stored_hash.clone())
                    .or_default()
                    .push((feed_kind.clone(), feed_id.clone()));
            }
            if !actual_occurrences
                .entry(stored_hash)
                .or_default()
                .insert(feed_key.clone())
            {
                duplicate_positions.insert((feed_key, position));
            }
            if feed_kind == "run_execution"
                && entry_kind == crate::storage::work::UNADMITTED_OBSERVATION_KIND
            {
                unadmitted_run_set.insert(feed_id);
            }
        }
    }

    let mut unadmitted_runs: Vec<String> = unadmitted_run_set.into_iter().collect();
    unadmitted_runs.sort();
    let fallback_imported_ids;
    let imported_ids = if let Some(inventory) = inventory {
        &inventory.imported_evidence_ids
    } else {
        let mut stmt =
            connection.prepare("SELECT object_id FROM work_task_sync_evidence_imported")?;
        let mut rows = stmt.query([])?;
        let mut set = HashSet::new();
        while let Some(row) = rows.next()? {
            if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)?
                && let Ok(text) = std::str::from_utf8(bytes)
            {
                set.insert(text.to_owned());
            }
        }
        fallback_imported_ids = set;
        &fallback_imported_ids
    };
    let precomputed_unadmitted = crate::storage::work::verify_unadmitted_observations_for_runs(
        connection,
        &unadmitted_runs,
        imported_ids,
    )?;

    let mut object_lookup = connection
        .prepare("SELECT object_kind, canonical_json FROM objects WHERE object_id = ?1")?;
    let mut object_cache: HashMap<(String, String), CachedFeedObject> = HashMap::new();

    // Pass 2: validate each distinct (object_id, entry_kind) once and apply
    // the cached verdict to every feed occurrence.
    let mut statement = connection.prepare(
        "SELECT feed_kind, feed_id, position, object_kind, object_id, work_id
         FROM work_feed_entries
         ORDER BY feed_kind, feed_id, position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut shared_disposal_batch =
        super::super::task_sync::shared_disposal::SharedDisposalBatchTracker::default();
    for row in rows {
        let (feed_kind, feed_id, position, entry_kind, stored_hash, projected_work_id) = row?;
        *checked += 1;
        let label = format!("work_feed:{feed_kind}:{feed_id}:{position}");
        let feed_key = format!("{feed_kind}:{feed_id}");
        if duplicate_positions.contains(&(feed_key.clone(), position)) {
            if feed_kind == "project"
                && entry_kind
                    == super::super::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND
            {
                shared_disposal_batch.invalidate_position(&feed_id, position);
                shared_disposal_batch.record_raw_invalid_work(
                    &feed_id,
                    projected_work_id.as_deref(),
                    position,
                );
            }
            invalid.push(label);
            continue;
        }
        // Preserve pre-optimization error order: a row without work_id binding
        // support carrying a projected work_id fails with
        // `unexpected_work_id_binding` (or invalid base) before any fallible
        // typed validation runs.
        if !allows_projected_work_id(&entry_kind) && projected_work_id.is_some() {
            let valid_base =
                validate_feed_object_base(&mut object_lookup, &stored_hash, &entry_kind)?
                    .is_some_and(|(hash, bytes)| CanonicalObject::stored(&hash, bytes).is_ok());
            if valid_base {
                invalid.push(format!("{label}:unexpected_work_id_binding"));
            } else {
                invalid.push(label);
            }
            continue;
        }
        let cache_key = (stored_hash.clone(), entry_kind.clone());
        let is_shared_disposal =
            entry_kind == super::super::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND;
        let shared_disposal_verdict = if is_shared_disposal {
            Some(validate_shared_disposal_feed_entry(
                connection,
                &mut object_lookup,
                &feed_kind,
                &feed_id,
                position,
                projected_work_id.as_deref(),
                &stored_hash,
                &mut shared_disposal_batch,
            )?)
        } else {
            if !object_cache.contains_key(&cache_key) {
                let computed = validate_feed_object_once(
                    connection,
                    &mut object_lookup,
                    work_items,
                    obligations,
                    raw_occurrences.as_ref(),
                    &precomputed_unadmitted,
                    &stored_hash,
                    &entry_kind,
                )?;
                object_cache.insert(cache_key.clone(), computed);
            }
            None
        };
        let verdict = shared_disposal_verdict
            .as_ref()
            .unwrap_or_else(|| &object_cache[&cache_key]);
        match verdict {
            CachedFeedObject::InvalidBase => {
                invalid.push(label);
            }
            CachedFeedObject::WorkEventDecodeFailed => {
                if projected_work_id.is_some() {
                    invalid.push(format!("{label}:work_id_binding"));
                } else {
                    invalid.push(format!("{label}:unsupported_or_unbound_object"));
                }
            }
            CachedFeedObject::RemoteProblem(problem) => {
                if projected_work_id.is_some() {
                    invalid.push(format!("{label}:unexpected_work_id_binding"));
                } else {
                    invalid.push(format!("{label}:remote_verification:{problem}"));
                }
            }
            CachedFeedObject::SharedDisposalInvalid { work_id } => {
                if *work_id == projected_work_id {
                    invalid.push(format!("{label}:shared_disposal_admission"));
                } else {
                    invalid.push(format!("{label}:work_id_binding"));
                }
            }
            CachedFeedObject::UnsupportedOrUnbound { work_event_work_id } => {
                if allows_projected_work_id(&entry_kind) {
                    if *work_event_work_id != projected_work_id {
                        invalid.push(format!("{label}:work_id_binding"));
                        continue;
                    }
                } else if projected_work_id.is_some() {
                    invalid.push(format!("{label}:unexpected_work_id_binding"));
                    continue;
                }
                invalid.push(format!("{label}:unsupported_or_unbound_object"));
            }
            CachedFeedObject::Valid {
                work_event_work_id,
                expected,
            } => {
                if allows_projected_work_id(&entry_kind) {
                    if *work_event_work_id != projected_work_id {
                        invalid.push(format!("{label}:work_id_binding"));
                        continue;
                    }
                } else if projected_work_id.is_some() {
                    invalid.push(format!("{label}:unexpected_work_id_binding"));
                    continue;
                }
                if !expected.contains(&feed_key) {
                    invalid.push(format!("{label}:wrong_membership"));
                }
                match expected_occurrences.entry(stored_hash) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(expected.clone());
                    }
                    std::collections::hash_map::Entry::Occupied(entry)
                        if entry.get() != expected =>
                    {
                        invalid.push(format!("{label}:inconsistent_typed_membership"));
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {}
                }
            }
        }
    }
    drop(statement);
    drop(object_lookup);

    for (hash, expected) in &expected_occurrences {
        *checked += 1;
        if actual_occurrences.get(hash) != Some(expected) {
            invalid.push(format!("work_feed_object:{hash}:occurrences"));
        }
    }
    verify_cross_feed_order(
        work_items,
        &expected_occurrences,
        &feed_sequences,
        checked,
        invalid,
    );

    let mut statement = connection.prepare(
        "SELECT head.feed_kind, head.feed_id, head.position,
                COUNT(entry.position), COALESCE(MIN(entry.position), 0),
                COALESCE(MAX(entry.position), 0)
         FROM work_feed_heads head
         LEFT JOIN work_feed_entries entry
           ON entry.feed_kind = head.feed_kind AND entry.feed_id = head.feed_id
         GROUP BY head.feed_kind, head.feed_id, head.position
         ORDER BY head.feed_kind, head.feed_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    for row in rows {
        let (feed_kind, feed_id, head, count, minimum, maximum) = row?;
        *checked += 1;
        if head <= 0 || count != head || minimum != 1 || maximum != head {
            invalid.push(format!("work_feed_head:{feed_kind}:{feed_id}"));
        }
    }
    drop(statement);

    let missing_heads = connection.query_row(
        "SELECT COUNT(*) FROM work_feed_entries entry
         LEFT JOIN work_feed_heads head
           ON head.feed_kind = entry.feed_kind AND head.feed_id = entry.feed_id
         WHERE head.feed_id IS NULL",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    *checked += 1;
    if missing_heads != 0 {
        invalid.push("work_feed_entries:missing_heads".into());
    }

    if let Some(inventory) = inventory {
        for (kind, hash) in &inventory.feed_required_objects {
            if !actual_occurrences.contains_key(hash)
                && !inventory.imported_evidence_ids.contains(hash)
            {
                *checked += 1;
                invalid.push(format!("{kind}:{hash}:missing_work_feeds"));
            }
        }
    } else {
        let mut statement = connection.prepare(
            "SELECT object.object_kind, object.object_id FROM objects object
             LEFT JOIN work_feed_entries entry
               ON entry.object_id = object.object_id
             WHERE object.object_kind IN (
                 'work_event', 'work_checkpoint', 'work_evidence', 'work_restored_evidence', 'work_observation', 'work_planning_decision', 'work_source_proposal',
                  'verification_evidence', 'environment_evidence', 'imported_evidence_consumption', 'named_root_binding', 'registered_host_run',
                 'remote_terminal_origin', 'remote_verification_association',
                 'work_obligation', 'work_obligation_resolution', 'unadmitted_execution_observation',
                 'task_sync_import_planning', 'task_sync_shared_disposal_admission', 'task_sync_producing_origin', 'task_sync_origin_recovery', 'task_sync_reconciliation_hold',
                 'task_sync_shared_import_version'
             )
               AND entry.object_id IS NULL
               AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record WHERE foreign_record.object_id=object.object_id)
             ORDER BY object.object_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            *checked += 1;
            let (kind, hash) = row?;
            invalid.push(format!("{kind}:{hash}:missing_work_feeds"));
        }
    }
    Ok(())
}

fn validate_feed_object_base(
    object_lookup: &mut rusqlite::Statement<'_>,
    stored_hash: &str,
    entry_kind: &str,
) -> Result<Option<(ObjectId, Vec<u8>)>, StoreError> {
    let Some(hash) = ObjectId::from_stored(stored_hash.to_owned()) else {
        return Ok(None);
    };
    let stored: Option<(String, Vec<u8>)> = object_lookup
        .query_row([stored_hash], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((object_kind, bytes)) = stored else {
        return Ok(None);
    };
    if object_kind != entry_kind {
        return Ok(None);
    }
    Ok(Some((hash, bytes)))
}

fn allows_projected_work_id(entry_kind: &str) -> bool {
    entry_kind == "work_event"
        || entry_kind == super::super::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND
        || entry_kind == crate::domain::WORK_PLANNING_DECISION_KIND
}

#[allow(
    clippy::too_many_arguments,
    reason = "feed position and batch tracker avoid O(N^2) rescanning across admission batches"
)]
fn validate_shared_disposal_feed_entry(
    connection: &Connection,
    object_lookup: &mut rusqlite::Statement<'_>,
    feed_kind: &str,
    feed_id: &str,
    position: i64,
    projected_work_id: Option<&str>,
    stored_hash: &str,
    batch_tracker: &mut super::super::task_sync::shared_disposal::SharedDisposalBatchTracker,
) -> Result<CachedFeedObject, StoreError> {
    let entry_kind = super::super::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND;
    let Some((hash, bytes)) = validate_feed_object_base(object_lookup, stored_hash, entry_kind)?
    else {
        if feed_kind == "project" {
            batch_tracker.invalidate_position(feed_id, position);
            batch_tracker.record_raw_invalid_work(feed_id, projected_work_id, position);
        }
        return Ok(CachedFeedObject::InvalidBase);
    };
    let Ok(admission) = CanonicalObject::decode_bytes::<
        super::super::task_sync::shared_disposal::TaskSyncSharedDisposalAdmission,
    >(&bytes) else {
        if feed_kind == "project" {
            batch_tracker.invalidate_position(feed_id, position);
            batch_tracker.record_raw_invalid_work(feed_id, projected_work_id, position);
        }
        if CanonicalObject::stored(&hash, bytes).is_err() {
            return Ok(CachedFeedObject::InvalidBase);
        }
        return Ok(CachedFeedObject::SharedDisposalInvalid { work_id: None });
    };
    let work_id = Some(admission.work_id.0.to_string());
    if feed_kind != "project"
        || feed_id != admission.project_id.0
        || projected_work_id != work_id.as_deref()
    {
        if feed_kind == "project" {
            batch_tracker.invalidate_position(feed_id, position);
            batch_tracker.record_raw_invalid_work(feed_id, projected_work_id, position);
        }
        return Ok(CachedFeedObject::SharedDisposalInvalid { work_id });
    }
    match super::super::task_sync::shared_disposal::verify_shared_disposal_admission_on(
        connection,
        &hash,
        &admission,
        position,
        batch_tracker,
    ) {
        Ok(()) => Ok(CachedFeedObject::Valid {
            work_event_work_id: work_id,
            expected: HashSet::from([format!("project:{}", admission.project_id.0)]),
        }),
        Err(StoreError::Sqlite(error)) => Err(StoreError::Sqlite(error)),
        Err(_) => Ok(CachedFeedObject::SharedDisposalInvalid { work_id }),
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "per-object feed dispatch covers every feedable canonical object kind in one place"
)]
fn validate_feed_object_once(
    connection: &Connection,
    object_lookup: &mut rusqlite::Statement<'_>,
    work_items: &HashMap<String, serde_json::Value>,
    obligations: &mut ObligationAudit<'_>,
    raw_occurrences: Option<&HashMap<String, Vec<(String, String)>>>,
    precomputed_unadmitted: &HashMap<ObjectId, bool>,
    stored_hash: &str,
    entry_kind: &str,
) -> Result<CachedFeedObject, StoreError> {
    let Some((hash, bytes)) = validate_feed_object_base(object_lookup, stored_hash, entry_kind)?
    else {
        return Ok(CachedFeedObject::InvalidBase);
    };
    if entry_kind == "work_event" {
        return Ok(match CanonicalObject::decode_bytes::<WorkEvent>(&bytes) {
            Ok(event) => CachedFeedObject::Valid {
                work_event_work_id: Some(event.work_id.0.to_string()),
                expected: expected_work_feeds(&event.project_id.0, event.root_id, event.run_id),
            },
            Err(_) => {
                if CanonicalObject::stored(&hash, bytes).is_err() {
                    CachedFeedObject::InvalidBase
                } else {
                    CachedFeedObject::WorkEventDecodeFailed
                }
            }
        });
    }
    let expected = match entry_kind {
        crate::task_sync::origin::recovery::RECOVERY_KIND => CanonicalObject::decode_bytes::<
            crate::task_sync::origin::recovery::RecoveryRecord,
        >(&bytes)
        .ok()
        .filter(|record| record.validate().is_ok())
        .map(|record| HashSet::from([format!("project:{}", record.project_id.0)])),
        crate::task_sync::origin::PRODUCING_ORIGIN_KIND => {
            CanonicalObject::decode_bytes::<crate::task_sync::origin::Enrollment>(&bytes)
                .ok()
                .map(|record| HashSet::from([format!("project:{}", record.project_id.0)]))
        }
        "task_sync_reconciliation_hold" => CanonicalObject::decode_bytes::<
            crate::task_sync::reconciliation::ReconciliationHold,
        >(&bytes)
        .ok()
        .map(|hold| HashSet::from([format!("project:{}", hold.project_id.0)])),
        "task_sync_shared_import_version" => CanonicalObject::decode_bytes::<
            crate::task_sync::reconciliation::SharedImportVersion,
        >(&bytes)
        .ok()
        .map(|version| HashSet::from([format!("project:{}", version.project_id.0)])),
        "registered_host_run" => {
            CanonicalObject::decode_bytes::<crate::domain::RegisteredHostRun>(&bytes)
                .ok()
                .filter(|producer| {
                    producer.schema_version == SCHEMA_VERSION
                        && producer.session_id
                            == producer.request.registration.initiating_session_id
                        && producer.actor.session_id.as_ref() == Some(&producer.session_id)
                        && producer.actor.run_id.as_deref()
                            == Some(
                                producer
                                    .request
                                    .registration
                                    .binding
                                    .run_id
                                    .0
                                    .to_string()
                                    .as_str(),
                            )
                        && crate::storage::work::registered_verification::validate_stored_request(
                            &producer.request,
                            producer.recorded_at,
                        )
                        .is_ok()
                })
                .and_then(|producer| {
                    expected_feeds_for_work(
                        work_items,
                        producer.request.registration.binding.work_id,
                        Some(producer.request.registration.binding.run_id),
                    )
                })
        }
        crate::domain::REMOTE_TERMINAL_ORIGIN_KIND => {
            match CanonicalObject::decode_bytes::<crate::domain::RemoteTerminalOrigin>(&bytes) {
                Ok(origin)
                    if crate::storage::work::remote_verification::origin_is_consistent_on(
                        connection, &hash, &origin,
                    )? =>
                {
                    Some(HashSet::from([format!("project:{}", origin.project_id.0)]))
                }
                _ => None,
            }
        }
        crate::domain::REMOTE_VERIFICATION_ASSOCIATION_KIND => {
            match CanonicalObject::decode_bytes::<crate::domain::RemoteVerificationAssociationRecord>(
                &bytes,
            ) {
                Ok(record) => {
                    if let Some(problem) =
                        crate::storage::work::remote_verification::association_problem_on(
                            connection, &hash, &record,
                        )?
                    {
                        return Ok(CachedFeedObject::RemoteProblem(problem.to_string()));
                    }
                    if record.is_in_item_scope() {
                        let binding = &record.request.association.binding;
                        expected_feeds_for_work(work_items, binding.work_id, Some(binding.run_id))
                    } else {
                        expected_refused_remote_feeds(
                            connection,
                            work_items,
                            raw_occurrences,
                            &hash,
                            &record,
                        )?
                    }
                }
                Err(_) => None,
            }
        }
        "work_checkpoint" => CanonicalObject::decode_bytes::<WorkCheckpoint>(&bytes)
            .ok()
            .and_then(|checkpoint| {
                expected_feeds_for_work(work_items, checkpoint.work_id, Some(checkpoint.run_id))
            }),
        "work_evidence" => CanonicalObject::decode_bytes::<WorkEvidence>(&bytes)
            .ok()
            .and_then(|evidence| {
                expected_feeds_for_work(work_items, evidence.work_id, Some(evidence.run_id))
            }),
        "work_restored_evidence" => CanonicalObject::decode_bytes::<RestoredWorkEvidence>(&bytes)
            .ok()
            .and_then(|evidence| expected_feeds_for_work(work_items, evidence.work_id, None)),
        "work_observation" => {
            CanonicalObject::decode_bytes::<crate::domain::WorkObservation>(&bytes)
                .ok()
                .and_then(|observation| {
                    expected_feeds_for_work(work_items, observation.work_id, None)
                })
        }
        crate::domain::WORK_PLANNING_DECISION_KIND => {
            let Ok(decision) =
                CanonicalObject::decode_bytes::<crate::domain::WorkPlanningDecision>(&bytes)
            else {
                return Ok(if CanonicalObject::stored(&hash, bytes).is_err() {
                    CachedFeedObject::InvalidBase
                } else {
                    CachedFeedObject::UnsupportedOrUnbound {
                        work_event_work_id: None,
                    }
                });
            };
            let work_id = Some(decision.work_id.0.to_string());
            let valid = super::super::decision::validate_decision_shape(&decision).is_ok()
                && expected_feeds_for_work(work_items, decision.work_id, None).is_some_and(
                    |feeds| {
                        feeds.contains(&format!("project:{}", decision.project_id.0))
                            && feeds.contains(&format!("root_work:{}", decision.root_id.0))
                    },
                );
            return Ok(if valid {
                CachedFeedObject::Valid {
                    work_event_work_id: work_id,
                    expected: HashSet::from([
                        format!(
                            "{}:{}",
                            super::super::decision::PROJECT_PLANNING_DECISIONS_FEED_KIND,
                            decision.project_id.0
                        ),
                        format!(
                            "{}:{}",
                            crate::domain::WORK_PLANNING_DECISION_KIND,
                            decision.work_id.0
                        ),
                    ]),
                }
            } else {
                CachedFeedObject::UnsupportedOrUnbound {
                    work_event_work_id: work_id,
                }
            });
        }
        "acceptance_evaluation" => {
            CanonicalObject::decode_bytes::<crate::domain::AcceptanceEvaluation>(&bytes)
                .ok()
                .filter(|evaluation| {
                    super::super::acceptance_evaluation::validate_evaluation_input_witness_on(
                        connection, evaluation,
                    )
                    .is_ok()
                })
                .and_then(|evaluation| {
                    expected_feeds_for_work(work_items, evaluation.work_id, Some(evaluation.run_id))
                })
        }
        "work_source_proposal" => {
            CanonicalObject::decode_bytes::<crate::domain::WorkSourceProposal>(&bytes)
                .ok()
                .and_then(|proposal| {
                    crate::storage::work::query::load_work_item(connection, proposal.work_id)
                        .ok()
                        .filter(|item| {
                            crate::storage::work::import::validate_proposal_on(
                                connection, item, &proposal,
                            )
                            .is_ok()
                        })
                        .and_then(|_| expected_feeds_for_work(work_items, proposal.work_id, None))
                })
        }
        "execution_observation" => CanonicalObject::decode_bytes::<ExecutionObservation>(&bytes)
            .ok()
            .map(|observation| {
                expected_execution_observation_feeds(connection, work_items, &observation)
            })
            .transpose()?
            .flatten(),
        "named_root_binding" => CanonicalObject::decode_bytes::<NamedRootBindingEvent>(&bytes)
            .ok()
            .map(|event| expected_named_root_binding_feeds(connection, work_items, &event))
            .transpose()?
            .flatten(),
        crate::storage::work::UNADMITTED_OBSERVATION_KIND => {
            match CanonicalObject::decode_bytes::<crate::domain::UnadmittedExecutionObservation>(
                &bytes,
            ) {
                Ok(observation) => {
                    let consistent = if let Some(&cached) = precomputed_unadmitted.get(&hash) {
                        cached
                    } else {
                        crate::storage::work::unadmitted_observation_is_consistent_on(
                            connection,
                            &observation,
                            &hash,
                        )?
                    };
                    if consistent {
                        expected_feeds_for_work(
                            work_items,
                            observation.binding.work_id,
                            Some(observation.binding.run_id),
                        )
                    } else {
                        None
                    }
                }
                Err(_) => None,
            }
        }
        "imported_evidence_consumption" => {
            let evidence = match super::super::task_sync::evidence::consumption::load_bytes_on(
                connection, &hash, &bytes,
            ) {
                Ok(evidence) => evidence,
                Err(error) => {
                    if CanonicalObject::stored(&hash, bytes).is_err() {
                        return Ok(CachedFeedObject::InvalidBase);
                    }
                    return Err(error);
                }
            };
            super::super::task_sync::evidence::consumption::expected_projection_for_record_on(
                connection, &evidence,
            )?;
            expected_feeds_for_work(
                work_items,
                evidence.request.binding.work_id,
                Some(evidence.request.binding.run_id),
            )
        }
        "verification_evidence" => CanonicalObject::decode_bytes::<VerificationEvidence>(&bytes)
            .ok()
            .and_then(|evidence| {
                expected_verification_projection(connection, &hash)
                    .ok()
                    .map(|_| evidence)
            })
            .and_then(|evidence| {
                expected_feeds_for_work(
                    work_items,
                    evidence.binding.work_id,
                    Some(evidence.binding.run_id),
                )
            }),
        "environment_evidence" => CanonicalObject::decode_bytes::<EnvironmentEvidence>(&bytes)
            .ok()
            .and_then(|evidence| {
                expected_environment_projection(connection, &hash)
                    .ok()
                    .map(|_| evidence)
            })
            .and_then(|evidence| {
                expected_feeds_for_work(
                    work_items,
                    evidence.binding.work_id,
                    Some(evidence.binding.run_id),
                )
            }),
        "work_obligation" => CanonicalObject::decode_bytes::<WorkObligation>(&bytes)
            .ok()
            .and_then(|obligation| {
                obligations
                    .binding(obligation.obligation_id)
                    .ok()
                    .filter(|record| record.definition == hash)
                    .map(|_| obligation)
            })
            .map(|obligation| {
                expected_work_feeds(
                    &obligation.project_id.0,
                    obligation.root_id,
                    Some(obligation.run_id),
                )
            }),
        "work_obligation_resolution" => CanonicalObject::decode_bytes::<
            WorkObligationResolutionEvent,
        >(&bytes)
        .ok()
        .and_then(|event| {
            obligations
                .binding(event.obligation_id)
                .ok()
                .filter(|record| record.resolution.as_ref() == Some(&hash))
        })
        .map(|obligation| {
            expected_work_feeds(&obligation.project.0, obligation.root, Some(obligation.run))
        }),
        "memory_version" => CanonicalObject::decode_bytes::<MemoryVersion>(&bytes)
            .ok()
            .map(|version| {
                expected_work_memory_feeds(
                    connection,
                    work_items,
                    raw_occurrences,
                    stored_hash,
                    &version,
                )
            })
            .transpose()?
            .flatten(),
        "memory_assertion_event" => CanonicalObject::decode_bytes::<MemoryAssertionEvent>(&bytes)
            .ok()
            .and_then(|assertion| {
                load_typed_work_object::<MemoryVersion>(
                    connection,
                    &assertion.version,
                    "memory_version",
                )
                .ok()
                .filter(|version| version.memory_id == assertion.memory_id)
            })
            .map(|version| {
                expected_work_memory_feeds(
                    connection,
                    work_items,
                    raw_occurrences,
                    stored_hash,
                    &version,
                )
            })
            .transpose()?
            .flatten(),
        crate::storage::work::task_sync::folder::IMPORT_PLANNING_KIND => {
            crate::storage::work::task_sync::folder::planning_project_bytes(&bytes)
                .map(|project| HashSet::from([format!("project:{}", project.0)]))
        }
        _ => None,
    };
    Ok(match expected {
        Some(expected) => CachedFeedObject::Valid {
            work_event_work_id: None,
            expected,
        },
        None => {
            if CanonicalObject::stored(&hash, bytes).is_err() {
                CachedFeedObject::InvalidBase
            } else {
                CachedFeedObject::UnsupportedOrUnbound {
                    work_event_work_id: None,
                }
            }
        }
    })
}

/// Historical refusals have only a project entry. New deliveries may also
/// have an item root entry, which never admits them to an execution feed.
fn expected_refused_remote_feeds(
    connection: &Connection,
    work_items: &HashMap<String, serde_json::Value>,
    raw_occurrences: Option<&HashMap<String, Vec<(String, String)>>>,
    id: &ObjectId,
    record: &crate::domain::RemoteVerificationAssociationRecord,
) -> Result<Option<HashSet<String>>, StoreError> {
    let has_root = if let Some(raw_map) = raw_occurrences {
        raw_map
            .get(id.as_str())
            .is_some_and(|feeds| feeds.iter().any(|(kind, _)| kind == "root_work"))
    } else {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_feed_entries WHERE object_id = ?1 AND feed_kind = 'root_work')",
            [id.as_str()],
            |row| row.get::<_, bool>(0),
        )?
    };
    let project_feed = format!("project:{}", record.project_id.0);
    if !has_root {
        return Ok(Some(HashSet::from([project_feed])));
    }
    Ok(
        expected_feeds_for_work(work_items, record.request.association.binding.work_id, None)
            .filter(|feeds| feeds.contains(&project_feed)),
    )
}

fn expected_work_memory_feeds(
    connection: &Connection,
    work_items: &HashMap<String, serde_json::Value>,
    raw_occurrences: Option<&HashMap<String, Vec<(String, String)>>>,
    object_id: &str,
    version: &MemoryVersion,
) -> Result<Option<HashSet<String>>, StoreError> {
    let crate::domain::Scope::Work { project, work } = &version.scope else {
        return Ok(None);
    };
    let Some(item) = work_items.get(&work.0.to_string()) else {
        return Ok(None);
    };
    let Some(item_project) = item.get("project_id").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    let Some(root_id) = item
        .get("root_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .map(WorkId)
    else {
        return Ok(None);
    };
    if item_project != project.0 {
        return Ok(None);
    }
    let fallback_feeds;
    let feeds: &[(String, String)] = if let Some(raw_map) = raw_occurrences {
        let Some(entries) = raw_map.get(object_id) else {
            return Ok(None);
        };
        entries.as_slice()
    } else {
        fallback_feeds = connection
            .prepare("SELECT feed_kind, feed_id FROM work_feed_entries WHERE object_id = ?1")?
            .query_map([object_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if fallback_feeds.is_empty() {
            return Ok(None);
        }
        fallback_feeds.as_slice()
    };
    let mut expected = HashSet::with_capacity(feeds.len());
    for (kind, id) in feeds {
        let valid = match kind.as_str() {
            "project" => id == &project.0,
            "root_work" => id == &root_id.0.to_string(),
            "run_execution" => connection
                .query_row(
                    "SELECT work_id FROM work_runs WHERE run_id = ?1",
                    [id.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_some_and(|run_work| run_work == work.0.to_string()),
            _ => false,
        };
        if !valid || !expected.insert(format!("{kind}:{id}")) {
            return Ok(None);
        }
    }
    let required = HashSet::from([
        format!("project:{}", project.0),
        format!("root_work:{}", root_id.0),
    ]);
    Ok(required.is_subset(&expected).then_some(expected))
}

fn expected_work_feeds(
    project_id: &str,
    root_id: WorkId,
    run_id: Option<WorkRunId>,
) -> HashSet<String> {
    let mut feeds = HashSet::from([
        format!("project:{project_id}"),
        format!("root_work:{}", root_id.0),
    ]);
    if let Some(run_id) = run_id {
        feeds.insert(format!("run_execution:{}", run_id.0));
    }
    feeds
}

fn expected_feeds_for_work(
    work_items: &HashMap<String, serde_json::Value>,
    work_id: WorkId,
    run_id: Option<WorkRunId>,
) -> Option<HashSet<String>> {
    let item = work_items.get(&work_id.0.to_string())?;
    let project_id = item.get("project_id")?.as_str()?;
    let root_id = uuid::Uuid::parse_str(item.get("root_id")?.as_str()?)
        .ok()
        .map(WorkId)?;
    Some(expected_work_feeds(project_id, root_id, run_id))
}

fn expected_execution_observation_feeds(
    connection: &Connection,
    work_items: &HashMap<String, serde_json::Value>,
    observation: &ExecutionObservation,
) -> Result<Option<HashSet<String>>, StoreError> {
    if observation.actor.session_id.as_ref() != Some(&observation.session_id)
        || observation.actor.run_id.as_deref()
            != Some(observation.binding.run_id.0.to_string().as_str())
        || observation.binding.work_revision <= 0
        || observation.binding.claim_fence <= 0
    {
        return Ok(None);
    }
    let Some(item) = work_items.get(&observation.binding.work_id.0.to_string()) else {
        return Ok(None);
    };
    if item.get("project_id").and_then(serde_json::Value::as_str)
        != Some(observation.project_id.0.as_str())
    {
        return Ok(None);
    }
    let Some(root_id) = item
        .get("root_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .map(WorkId)
    else {
        return Ok(None);
    };
    let relation_matches = connection
        .query_row(
            "SELECT 1 FROM work_runs run
             JOIN work_root_executions execution
               ON execution.root_execution_id = run.root_execution_id
             WHERE run.run_id = ?1 AND run.work_id = ?2
               AND run.root_execution_id = ?3 AND execution.root_id = ?4",
            params![
                observation.binding.run_id.0.to_string(),
                observation.binding.work_id.0.to_string(),
                observation.binding.root_execution_id.0.to_string(),
                root_id.0.to_string()
            ],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok(relation_matches.then(|| {
        expected_work_feeds(
            &observation.project_id.0,
            root_id,
            Some(observation.binding.run_id),
        )
    }))
}

fn expected_named_root_binding_feeds(
    connection: &Connection,
    work_items: &HashMap<String, serde_json::Value>,
    event: &NamedRootBindingEvent,
) -> Result<Option<HashSet<String>>, StoreError> {
    if event.actor.session_id.as_ref() != Some(&event.session_id)
        || event.actor.run_id.as_deref() != Some(event.run_id.0.to_string().as_str())
        || event.claim_fence <= 0
        || event.workspace_id.trim() != event.workspace_id
        || event.workspace_id.is_empty()
        || event.workspace_id.len() > 512
        || event.generation <= 0
        || event.named_at > event.recorded_at
        || (event.kind == NamedRootBindingKind::Bound) != event.end_reason.is_none()
    {
        return Ok(None);
    }
    let Some(item) = work_items.get(&event.work_id.0.to_string()) else {
        return Ok(None);
    };
    if item.get("project_id").and_then(serde_json::Value::as_str)
        != Some(event.project_id.0.as_str())
    {
        return Ok(None);
    }
    let relation_matches = connection
        .query_row(
            "SELECT 1 FROM work_runs run
             JOIN work_root_executions root
               ON root.root_execution_id = run.root_execution_id
             WHERE run.run_id = ?1 AND run.work_id = ?2
               AND run.root_execution_id = ?3 AND root.root_id = ?4",
            params![
                event.run_id.0.to_string(),
                event.work_id.0.to_string(),
                event.root_execution_id.0.to_string(),
                item.get("root_id").and_then(serde_json::Value::as_str)
            ],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok(relation_matches
        .then(|| expected_feeds_for_work(work_items, event.work_id, Some(event.run_id)))
        .flatten())
}

fn verify_cross_feed_order(
    work_items: &HashMap<String, serde_json::Value>,
    expected_occurrences: &HashMap<String, HashSet<String>>,
    feed_sequences: &HashMap<String, Vec<String>>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) {
    let mut parent_by_child: HashMap<&str, String> = HashMap::new();
    let mut children_by_parent: HashMap<String, HashSet<&str>> = HashMap::new();
    for (feed, sequence) in feed_sequences {
        let parent_feed = if let Some(root_id) = feed.strip_prefix("root_work:") {
            work_items.get(root_id).and_then(|item| {
                item.get("project_id")
                    .and_then(serde_json::Value::as_str)
                    .map(|project| format!("project:{project}"))
            })
        } else if feed.starts_with("run_execution:") {
            sequence.iter().find_map(|hash| {
                expected_occurrences.get(hash).and_then(|feeds| {
                    feeds
                        .iter()
                        .find(|candidate| candidate.starts_with("root_work:"))
                        .cloned()
                })
            })
        } else {
            None
        };
        if let Some(parent_feed) = parent_feed {
            parent_by_child.insert(feed.as_str(), parent_feed.clone());
            children_by_parent
                .entry(parent_feed)
                .or_default()
                .insert(feed.as_str());
        }
    }

    // Group each parent feed's entries once in O(N) instead of scanning the
    // full parent feed for every child feed in O(children * N).
    let mut projected_by_child: HashMap<&str, Vec<&str>> = HashMap::new();
    for (parent_feed, children) in &children_by_parent {
        let Some(parent_sequence) = feed_sequences.get(parent_feed) else {
            continue;
        };
        for hash in parent_sequence {
            let Some(feeds) = expected_occurrences.get(hash) else {
                continue;
            };
            for candidate in feeds {
                if let Some(&child) = children.get(candidate.as_str()) {
                    projected_by_child
                        .entry(child)
                        .or_default()
                        .push(hash.as_str());
                }
            }
        }
    }

    for (feed, sequence) in feed_sequences {
        if !parent_by_child.contains_key(feed.as_str()) {
            continue;
        }
        *checked += 1;
        let projected = projected_by_child
            .get(feed.as_str())
            .map_or(&[][..], Vec::as_slice);
        let actual_matches = projected.len() == sequence.len()
            && projected
                .iter()
                .zip(sequence.iter())
                .all(|(left, right)| *left == right.as_str());
        if !actual_matches {
            invalid.push(format!("work_feed_order:{feed}"));
        }
    }
}

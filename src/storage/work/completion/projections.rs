//! Completion-side verification of rebuildable projections through the integrity helpers.

use crate::storage::work::observation;

use super::{
    CanonicalObject, ChildRequirement, CompletionSeal, Connection, EvidenceProjectionRow, FeedId,
    HashMap, HashSet, MemoryAssertionEvent, MemoryVersion, ObjectId, ObligationAudit,
    OptionalExtension, RestoredRecord, SCHEMA_VERSION, SqliteStore, StoreError, WorkBlocker,
    WorkClaim, WorkClaimState, WorkEvent, WorkEvidence, WorkEvidenceKind, WorkHandoffOffer, WorkId,
    WorkItem, WorkLifecycle, WorkRelationBasis, WorkRelationBlockerBasis, WorkRun, WorkRunState,
    WorkTransition, apply_work_relation_transition, empty_work_relation_basis,
    expected_environment_projection, expected_verification_projection,
    latest_canonical_work_event_for_item_optional, load_typed_work_object, load_work_item,
    parse_work_id, validate_gate_evidence_chain, validate_work_evidence_event_phase_on,
    verify_anchored_memory_feeds, verify_blocker_rows, verify_canonical_work_rows,
    verify_completion_rows, verify_evidence_rows, verify_json_projection, verify_obligation_rows,
    verify_prerequisite_rows, verify_required_child_waiver_bindings, verify_restored_evidence_rows,
    verify_work_catalog_projections, verify_work_feed_integrity, verify_work_protocol_attempts,
    verify_work_scalar_bindings, work_relation_fingerprint,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! {
    // One-shot deterministic writer interleaving, absent from production builds.
    static AFTER_EVENT_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

impl SqliteStore {
    #[cfg(test)]
    pub(in crate::storage) fn verify_work_projections(
        &self,
    ) -> Result<(usize, Vec<String>), StoreError> {
        Self::verify_work_projections_on(&self.connection)
    }

    pub(in crate::storage) fn verify_work_projections_with_inventory(
        &self,
        inventory: &crate::storage::doctor::DoctorObjectInventory,
    ) -> Result<(usize, Vec<String>), StoreError> {
        Self::verify_work_projections_on_with_inventory(&self.connection, Some(inventory))
    }

    pub(in crate::storage) fn verify_work_projections_on(
        connection: &Connection,
    ) -> Result<(usize, Vec<String>), StoreError> {
        Self::verify_work_projections_on_with_inventory(connection, None)
    }

    fn verify_work_projections_on_with_inventory(
        connection: &Connection,
        inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    ) -> Result<(usize, Vec<String>), StoreError> {
        // Graph snapshots and doctor already own a transaction; standalone
        // integrity callers need the same event/projection read consistency.
        if connection.is_autocommit() {
            let snapshot = connection.unchecked_transaction()?;
            let report = Self::verify_work_projections_on_with_inventory(&snapshot, inventory)?;
            snapshot.commit()?;
            return Ok(report);
        }
        let mut obligations = ObligationAudit::with_source_changed(
            connection,
            inventory.map(|inv| &inv.source_changed),
        );
        Self::verify_work_projections_with_obligations_on(connection, &mut obligations, inventory)
    }

    fn verify_work_projections_with_obligations_on(
        connection: &Connection,
        obligations: &mut ObligationAudit<'_>,
        inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    ) -> Result<(usize, Vec<String>), StoreError> {
        let _origin_scope = super::super::task_sync::enter_origin_scope(connection)?;
        let mut checked = 0_usize;
        let mut invalid = Vec::new();
        super::super::task_sync::evidence::verify(
            connection,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        super::super::task_sync::verify_origins(connection, inventory, &mut checked, &mut invalid)?;
        super::super::task_sync::verify_exchange(connection, inventory, &mut checked, &mut invalid);
        super::super::task_sync::reconciliation::verify_reconciliation(
            connection,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        let mut seen_events = HashSet::new();
        let mut work_items = HashMap::new();
        let mut runs = HashMap::new();
        let mut root_executions = HashMap::new();
        let mut root_event_heads = Vec::new();
        let mut claims = HashMap::new();
        let mut handoffs = HashMap::new();
        let mut blockers = HashMap::new();
        let mut prerequisite_rows = HashMap::new();
        let mut blocker_rows = HashMap::new();
        let mut relation_bases = HashMap::new();
        let mut evidence_rows = HashMap::new();
        let mut gate_heads = HashMap::new();
        let mut completion_rows = HashMap::new();
        let mut latest_lifecycle_rows = HashMap::<String, (i64, i64, ObjectId)>::new();
        let mut waived = Vec::new();
        let mut audit = super::super::root_state::Audit::default();

        let restored_episode_stats = seed_restored_projection_expectations(
            connection,
            inventory,
            &mut work_items,
            &mut blockers,
            &mut prerequisite_rows,
            &mut blocker_rows,
            &mut relation_bases,
            &mut checked,
            &mut invalid,
        )?;

        let mut statement = connection.prepare(
            "SELECT entry.feed_id, entry.position, entry.object_id,
                    object.object_kind, object.canonical_json
             FROM work_feed_entries entry
             LEFT JOIN objects object ON object.object_id = entry.object_id
             WHERE entry.feed_kind = 'project' AND entry.object_kind = 'work_event'
             ORDER BY entry.feed_id, entry.position",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
            ))
        })?;
        for row in rows {
            let (feed_id, position, stored_hash, object_kind, bytes) = row?;
            checked += 1;
            let label = format!("work_event:{feed_id}:{position}:{stored_hash}");
            let Some(hash) = ObjectId::from_stored(stored_hash) else {
                invalid.push(label);
                continue;
            };
            let Some(bytes) = bytes else {
                invalid.push(label);
                continue;
            };
            if object_kind.as_deref() != Some("work_event") || !seen_events.insert(hash.clone()) {
                invalid.push(label);
                continue;
            }
            let event = CanonicalObject::stored(&hash, bytes).and_then(|object| {
                Ok((
                    object.decode::<WorkEvent>()?,
                    object.decode::<serde_json::Value>()?,
                ))
            });
            let (event, mut event_json) = match event {
                Ok(decoded) => decoded,
                Err(error) => {
                    invalid.push(crate::storage::decode_failure_label(label, &error));
                    continue;
                }
            };
            let internally_bound = event.schema_version == SCHEMA_VERSION
                && event.project_id.0 == feed_id
                && event.work_id == event.work.work_id
                && event.root_id == event.work.root_id
                && event.project_id == event.work.project_id
                && event.revision == event.work.revision
                && event.run.as_ref().is_none_or(|run| {
                    event.run_id == Some(run.run_id) && run.work_id == event.work_id
                })
                && event.root_execution.as_ref().is_none_or(|execution| {
                    execution.project_id == event.project_id && execution.root_id == event.root_id
                })
                && event.claim.as_ref().is_none_or(|claim| {
                    claim.work_id == event.work_id && event.run_id == Some(claim.run_id)
                })
                && event.handoff_offer.as_ref().is_none_or(|offer| {
                    offer.work_id == event.work_id && event.run_id == Some(offer.run_id)
                })
                && event
                    .blocker
                    .as_ref()
                    .is_none_or(|blocker| blocker.work_id == event.work_id);
            if !internally_bound {
                invalid.push(label);
                continue;
            }
            if let Err(error) = super::super::task_sync::reconciliation::validate_retirement_on(
                connection, &hash, &event,
            ) {
                invalid.push(format!("{label}:import_retirement:{error}"));
                continue;
            }
            let current_basis = relation_bases
                .entry(event.work_id)
                .or_insert_with(empty_work_relation_basis);
            if apply_work_relation_transition(
                current_basis,
                &event.transition,
                event.blocker.as_ref(),
            )
            .is_err()
                || work_relation_fingerprint(current_basis)
                    .map_or(true, |actual| actual != event.relation_fingerprint)
            {
                invalid.push(format!("{label}:relation_fingerprint"));
                continue;
            }
            if matches!(
                event.transition,
                WorkTransition::Completed { .. }
                    | WorkTransition::CompletionReported { .. }
                    | WorkTransition::Reopened { .. }
            ) {
                latest_lifecycle_rows
                    .entry(event.work_id.0.to_string())
                    .and_modify(|(count, pos, id)| {
                        *count += 1;
                        *pos = position;
                        *id = hash.clone();
                    })
                    .or_insert((1, position, hash.clone()));
            }
            match &event.transition {
                WorkTransition::CompletionReported { .. } => {
                    if let Err(error) =
                        super::super::task_sync::reported::validate_on(connection, &event)
                    {
                        invalid.push(format!("{label}:reported_completion:{error}"));
                    }
                }
                WorkTransition::Created { prerequisites } => {
                    for prerequisite in prerequisites {
                        prerequisite_rows.insert(
                            (event.work_id.0.to_string(), prerequisite.0.to_string()),
                            hash.as_str().to_owned(),
                        );
                    }
                }
                WorkTransition::Disposed {
                    lifecycle,
                    replacement_id,
                    ..
                } => {
                    let transition_is_bound = *lifecycle == event.work.lifecycle
                        && *replacement_id == event.work.superseded_by
                        && matches!(
                            lifecycle,
                            WorkLifecycle::Cancelled | WorkLifecycle::Superseded
                        );
                    if !transition_is_bound {
                        invalid.push(format!("{label}:invalid_disposal_binding"));
                    }
                }
                WorkTransition::RequiredChildWaived {
                    child_id,
                    child_revision,
                    ..
                } => {
                    let child = load_work_item(connection, *child_id);
                    let transition_is_bound = child.as_ref().is_ok_and(|child| {
                        child.parent_id == Some(event.work_id)
                            && child.child_requirement == ChildRequirement::Required
                            && matches!(
                                child.lifecycle,
                                WorkLifecycle::Cancelled | WorkLifecycle::Superseded
                            )
                            && child.revision == *child_revision
                    });
                    // The root state at this event is read after the scan,
                    // from the one replay of its generation.
                    match event.root_execution.as_ref() {
                        Some(execution) if transition_is_bound => waived.push((
                            label.clone(),
                            execution.clone(),
                            *child_id,
                            *child_revision,
                        )),
                        _ => invalid.push(format!("{label}:invalid_required_child_waiver")),
                    }
                }
                WorkTransition::PrerequisiteAdded {
                    prerequisite_id, ..
                } => {
                    prerequisite_rows.insert(
                        (event.work_id.0.to_string(), prerequisite_id.0.to_string()),
                        hash.as_str().to_owned(),
                    );
                }
                WorkTransition::PrerequisiteRemoved {
                    prerequisite_id, ..
                } => {
                    prerequisite_rows
                        .remove(&(event.work_id.0.to_string(), prerequisite_id.0.to_string()));
                }
                WorkTransition::Blocked { blocker_id } => {
                    if event
                        .blocker
                        .as_ref()
                        .map(|blocker| blocker.blocker_id.as_str())
                        == Some(blocker_id.as_str())
                    {
                        blocker_rows.insert(
                            blocker_id.clone(),
                            (
                                "active".to_owned(),
                                hash.as_str().to_owned(),
                                None::<String>,
                            ),
                        );
                    } else {
                        invalid.push(label.clone());
                    }
                }
                WorkTransition::Unblocked { blocker_id } => {
                    if let Some((state, _, cleared)) = blocker_rows.get_mut(blocker_id) {
                        *state = "cleared".into();
                        *cleared = Some(hash.as_str().to_owned());
                    } else {
                        invalid.push(format!("{label}:missing_block_event"));
                    }
                }
                WorkTransition::EvidenceAdded { evidence } => {
                    match load_typed_work_object::<WorkEvidence>(
                        connection,
                        evidence,
                        "work_evidence",
                    ) {
                        Ok(value)
                            if value.work_id == event.work_id
                                && Some(value.run_id) == event.run_id =>
                        {
                            if validate_work_evidence_event_phase_on(
                                connection, evidence, &value, &event,
                            )
                            .is_err()
                            {
                                invalid.push(format!("{label}:invalid_evidence_phase"));
                                continue;
                            }
                            if validate_gate_evidence_chain(evidence, &value, &mut gate_heads)
                                .is_err()
                            {
                                invalid.push(format!("{label}:invalid_gate_chain"));
                                continue;
                            }
                            evidence_rows.insert(
                                evidence.as_str().to_owned(),
                                EvidenceProjectionRow {
                                    work_id: value.work_id.0.to_string(),
                                    run_id: value.run_id.0.to_string(),
                                    evidence_kind: "generic".into(),
                                    workspace_id: None,
                                    source_revision: None,
                                    producer_session_id: None,
                                    producer_observation_id: None,
                                    check_fingerprint: None,
                                    verification_result: None,
                                    observed_at_ms: None,
                                    environment_fingerprint: None,
                                    environment_evidence_id: None,
                                    components_json: None,
                                },
                            );
                        }
                        _ => invalid.push(format!("{label}:invalid_evidence_binding")),
                    }
                }
                WorkTransition::MemoryCaptured { version, assertion } => {
                    let binding = load_typed_work_object::<MemoryVersion>(
                        connection,
                        version,
                        "memory_version",
                    )
                    .and_then(|memory| {
                        let assertion_event = load_typed_work_object::<MemoryAssertionEvent>(
                            connection,
                            assertion,
                            "memory_assertion_event",
                        )?;
                        Ok((memory, assertion_event))
                    });
                    let valid = binding.is_ok_and(|(memory, assertion_event)| {
                        matches!(
                            memory.scope,
                            crate::domain::Scope::Work { ref project, work }
                                if project == &event.project_id && work == event.work_id
                        ) && memory.memory_id == assertion_event.memory_id
                            && assertion_event.version == *version
                            && memory.actor == event.actor
                            && assertion_event.actor == event.actor
                            && memory.created_at == event.created_at
                            && assertion_event.created_at == event.created_at
                            && event.claim.as_ref().is_some_and(|claim| {
                                event.actor.session_id.as_ref() == Some(&claim.holder)
                                    && claim.state == WorkClaimState::Active
                                    && claim.expires_at > event.created_at
                            })
                    });
                    if !valid {
                        invalid.push(format!("{label}:invalid_memory_capture_binding"));
                    }
                }
                WorkTransition::TypedEvidenceAdded {
                    evidence,
                    evidence_kind,
                } => {
                    let expected = match evidence_kind {
                        WorkEvidenceKind::Generic => None,
                        WorkEvidenceKind::Verification => {
                            expected_verification_projection(connection, evidence).ok()
                        }
                        WorkEvidenceKind::Environment => {
                            expected_environment_projection(connection, evidence).ok()
                        }
                        WorkEvidenceKind::Imported => {
                            super::super::task_sync::evidence::consumption::expected_projection_on(
                                connection, evidence,
                            )
                            .ok()
                        }
                    };
                    if let Some(expected) = expected.filter(|expected| {
                        expected.work_id == event.work_id.0.to_string()
                            && event
                                .run_id
                                .is_some_and(|run_id| expected.run_id == run_id.0.to_string())
                    }) {
                        evidence_rows.insert(evidence.as_str().to_owned(), expected);
                    } else {
                        invalid.push(format!("{label}:invalid_typed_evidence_binding"));
                    }
                }
                WorkTransition::Completed { seal } => {
                    match load_typed_work_object::<serde_json::Value>(
                        connection,
                        seal,
                        "completion_seal",
                    )
                    .and_then(|json| {
                        let value = serde_json::from_value::<CompletionSeal>(json.clone())?;
                        Ok((value, json))
                    }) {
                        Ok((value, json))
                            if value.work_id == event.work_id
                                && value.root_id == event.root_id
                                && Some(value.run_id) == event.run_id
                                && value.completion_cut.feed
                                    == FeedId::RunExecution(value.run_id)
                                && event.run.as_ref().is_some_and(|run| {
                                    run.state == WorkRunState::Completed
                                        && run.completion_seal.as_ref() == Some(seal)
                                })
                                && super::validate_seal_root_event(
                                    connection, &value, seal, &event,
                                )
                                .is_ok() =>
                        {
                            completion_rows.insert(
                                seal.as_str().to_owned(),
                                (
                                    value.work_id.0.to_string(),
                                    value.run_id.0.to_string(),
                                    value.root_execution_id.0.to_string(),
                                    json,
                                ),
                            );
                        }
                        _ => invalid.push(format!("{label}:invalid_completion_binding")),
                    }
                }
                _ => {}
            }
            // Retain the verified source representation. The projection verifier
            // decodes both sides into the same domain type: a writer may refresh
            // a projection with explicit defaults without appending a new event.
            work_items.insert(event.work_id.0.to_string(), event_json["work"].take());
            if let Some(run) = event.run {
                runs.insert(run.run_id.0.to_string(), event_json["run"].take());
            }
            if let Some(execution) = event.root_execution {
                root_event_heads.push(execution.clone());
                root_executions.insert(execution.root_execution_id.0.to_string(), execution);
            }
            if let Some(claim) = event.claim {
                claims.insert(claim.run_id.0.to_string(), event_json["claim"].take());
            }
            if let Some(offer) = event.handoff_offer {
                handoffs.insert(
                    offer.offer_id.0.to_string(),
                    event_json["handoff_offer"].take(),
                );
            }
            if let Some(blocker) = event.blocker {
                blockers.insert(blocker.blocker_id.clone(), event_json["blocker"].take());
            }
        }
        drop(statement);
        for (label, execution, child_id, child_revision) in waived {
            let bound = root_executions
                .get(&execution.root_execution_id.0.to_string())
                .and_then(|last| audit.history(connection, last))
                .and_then(|history| history.child_waiver_at(&execution, child_id))
                .is_some_and(|waiver| waiver.work_revision == child_revision);
            if !bound {
                invalid.push(format!("{label}:invalid_required_child_waiver"));
            }
        }

        #[cfg(test)]
        if let Some(after_scan) = AFTER_EVENT_SCAN.with(|callback| callback.borrow_mut().take()) {
            after_scan();
        }

        verify_json_projection::<WorkItem>(
            connection,
            "work_item",
            "SELECT work_id, item_json FROM work_items ORDER BY work_id",
            &work_items,
            &mut checked,
            &mut invalid,
        )?;
        verify_json_projection::<WorkRun>(
            connection,
            "work_run",
            "SELECT run_id, run_json FROM work_runs ORDER BY run_id",
            &runs,
            &mut checked,
            &mut invalid,
        )?;
        super::super::root_state::verify_projections(
            connection,
            &mut audit,
            &root_executions,
            &root_event_heads,
            &mut checked,
            &mut invalid,
        )?;
        verify_json_projection::<WorkClaim>(
            connection,
            "work_claim",
            "SELECT run_id, claim_json FROM work_claims ORDER BY run_id",
            &claims,
            &mut checked,
            &mut invalid,
        )?;
        verify_json_projection::<WorkHandoffOffer>(
            connection,
            "work_handoff_offer",
            "SELECT offer_id, offer_json FROM work_handoff_offers ORDER BY offer_id",
            &handoffs,
            &mut checked,
            &mut invalid,
        )?;
        verify_json_projection::<WorkBlocker>(
            connection,
            "work_blocker",
            "SELECT blocker_id, blocker_json FROM work_blockers ORDER BY blocker_id",
            &blockers,
            &mut checked,
            &mut invalid,
        )?;
        verify_prerequisite_rows(connection, &prerequisite_rows, &mut checked, &mut invalid)?;
        verify_blocker_rows(connection, &blocker_rows, &mut checked, &mut invalid)?;
        verify_evidence_rows(connection, &evidence_rows, &mut checked, &mut invalid)?;
        verify_restored_evidence_rows(connection, inventory, &mut checked, &mut invalid)?;
        observation::verify_rows(connection, inventory, &mut checked, &mut invalid)?;
        verify_obligation_rows(
            connection,
            obligations,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        verify_completion_rows(
            connection,
            &completion_rows,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        verify_native_completion_counts(
            connection,
            &completion_rows,
            &latest_lifecycle_rows,
            &mut checked,
            &mut invalid,
        )?;
        verify_completion_episode_bounds(
            connection,
            &restored_episode_stats,
            &completion_rows,
            &latest_lifecycle_rows,
            &mut checked,
            &mut invalid,
        )?;
        verify_work_feed_integrity(
            connection,
            &work_items,
            obligations,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        verify_work_catalog_projections(connection, &mut checked, &mut invalid)?;
        super::super::note_index::verify(connection, &mut checked, &mut invalid)?;
        super::super::feed_tasks::verify(connection, &mut checked, &mut invalid)?;
        super::super::open_participation::verify(connection, &mut checked, &mut invalid)?;
        super::super::task_sync::baseline::verify(connection, &mut checked, &mut invalid)?;
        super::super::task_sync::shared_disposal::verify(connection, &mut checked, &mut invalid)?;
        super::super::task_sync::folder_head::verify(
            connection,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        super::super::task_sync::closure::documents::verify(
            connection,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        super::super::task_sync::closure::source::verify(connection, &mut checked, &mut invalid)?;
        super::super::task_sync::closure::graph::verify(
            connection,
            inventory,
            &mut checked,
            &mut invalid,
        )?;
        verify_work_scalar_bindings(connection, &mut checked, &mut invalid)?;
        verify_canonical_work_rows(connection, &mut checked, &mut invalid)?;
        verify_required_child_waiver_bindings(connection, &mut audit, &mut checked, &mut invalid)?;
        verify_work_protocol_attempts(connection, &mut checked, &mut invalid)?;
        crate::storage::work::integrity::verify_named_root_history(
            connection,
            &mut checked,
            &mut invalid,
        )?;
        crate::storage::work::receipts::verify_work_operation_results(
            connection,
            inventory.and_then(|inv| inv.opened_obligations.as_ref()),
            &mut checked,
            &mut invalid,
        )?;
        verify_anchored_memory_feeds(connection, inventory, &mut checked, &mut invalid)?;
        report_each_seal_representation_loss_once(&mut invalid);
        Ok((checked, invalid))
    }
}

// Two checks can name a canonical seal that does not survive its own type:
// the run-binding check, which reads it through its completion event, and the
// comparison of the projection with the object it names. Each stays a
// detector, because either can see a case the other cannot, but one cause is
// reported once per seal. Every other finding keeps its place and count.
fn report_each_seal_representation_loss_once(invalid: &mut Vec<String>) {
    let mut reported = HashSet::new();
    invalid.retain(|label| {
        !(label.starts_with("completion_seal:") && label.ends_with(":canonical_representation"))
            || reported.insert(label.clone())
    });
}

#[allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "integrity reconstruction fills the same projection maps as native event replay"
)]
fn seed_restored_projection_expectations(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    work_items: &mut HashMap<String, serde_json::Value>,
    blockers: &mut HashMap<String, serde_json::Value>,
    prerequisite_rows: &mut HashMap<(String, String), String>,
    blocker_rows: &mut HashMap<String, (String, String, Option<String>)>,
    relation_bases: &mut HashMap<WorkId, WorkRelationBasis>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<
    HashMap<
        WorkId,
        (
            i64,
            i64,
            ObjectId,
            super::super::query::RestoredEpisodeStats,
            i64,
        ),
    >,
    StoreError,
> {
    let rows = connection
        .prepare(
            "SELECT record.work_id, record.generation_index, record.record_id,
                    record.max_explicit_episode, record.untagged_episode_slots,
                    record.note_count,
                    record.disposal_lifecycle, record.disposal_superseded_by, record.disposal_reason,
                    object.object_kind, object.canonical_json
             FROM work_restored_records record
             LEFT JOIN objects object ON object.object_id = record.record_id
             ORDER BY record.work_id, record.generation_index",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                super::super::query::RestoredEpisodeStats {
                    max_explicit_episode: row.get(3)?,
                    untagged_episode_slots: row.get(4)?,
                },
                row.get::<_, i64>(5)?,
                (
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ),
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<Vec<u8>>>(10)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let projected_record_ids: HashSet<String> = rows.iter().map(|row| row.2.clone()).collect();
    let mut latest = HashMap::<WorkId, (i64, ObjectId, RestoredRecord)>::new();
    let mut latest_correction = HashMap::<WorkId, (i64, ObjectId, RestoredRecord)>::new();
    // Reports made after native execution are history layers, not the
    // initial relation cut from which that execution's events replay.
    let reported =
        if let Some(events) = inventory.and_then(|inv| inv.completion_reported_events.as_ref()) {
            let imported = &inventory.expect("inventory present").imported_evidence_ids;
            events
                .iter()
                .filter(|(event_id, _)| !imported.contains(event_id))
                .map(|(_, record_id)| record_id.clone())
                .collect::<HashSet<_>>()
        } else {
            connection
                .prepare(
                    "SELECT json_extract(canonical_json, '$.transition.record') FROM objects
             WHERE object_kind='work_event'
             AND json_extract(canonical_json, '$.transition.kind')='completion_reported'
             AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record
                            WHERE foreign_record.object_id=objects.object_id)",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<HashSet<_>, _>>()?
        };
    let mut next_generation = HashMap::<WorkId, i64>::new();
    let mut expected_binding_state = HashMap::<(String, i64), String>::new();
    let mut saw_local = HashSet::<WorkId>::new();
    let mut prev_episode_stats = HashMap::<
        WorkId,
        (
            i64,
            i64,
            ObjectId,
            super::super::query::RestoredEpisodeStats,
            i64,
        ),
    >::new();
    for (
        stored_work_id,
        generation,
        stored_hash,
        stored_stats,
        stored_note_count,
        (stored_disposal_lifecycle, stored_disposal_superseded_by, stored_disposal_reason),
        object_kind,
        bytes,
    ) in rows
    {
        *checked += 1;
        let label = format!("work_restored_record:{stored_work_id}:{generation}:{stored_hash}");
        let parsed = parse_work_id(&stored_work_id);
        let hash = ObjectId::from_stored(stored_hash.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(stored_hash.clone()));
        let Some(bytes) = bytes else {
            invalid.push(label);
            continue;
        };
        let record = hash.as_ref().ok().and_then(|hash| {
            CanonicalObject::stored(hash, bytes)
                .and_then(|object| object.decode::<RestoredRecord>())
                .ok()
        });
        let (Ok(work_id), Ok(hash), Some(record)) = (parsed, hash, record) else {
            invalid.push(label);
            continue;
        };
        let expected_generation = next_generation.entry(work_id).or_default();
        let (prev_inherited, prev, prev_notes) = prev_episode_stats.get(&work_id).map_or_else(
            || {
                (
                    0i64,
                    super::super::query::RestoredEpisodeStats::initial(),
                    0i64,
                )
            },
            |(inherited, _, _, stats, notes)| (*inherited, *stats, *notes),
        );
        let expected_stats = super::super::query::next_restored_episode_stats(prev, &record);
        let (
            expected_disposal_lifecycle,
            expected_disposal_superseded_by,
            expected_disposal_reason,
        ) = super::super::task_sync::shared_disposal::restored_disposal_summary(&record);
        let internally_bound = object_kind.as_deref() == Some("work_restored_record")
            && record.schema_version == crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
            && record.work_id == work_id
            && record.item.work_id == work_id
            && i64::try_from(record.generation_index).ok() == Some(generation)
            && generation == *expected_generation
            && stored_stats == expected_stats
            && i64::try_from(record.history.notes.len()).ok() == Some(stored_note_count)
            && stored_disposal_lifecycle.as_deref() == expected_disposal_lifecycle
            && stored_disposal_superseded_by == expected_disposal_superseded_by
            && stored_disposal_reason == expected_disposal_reason;
        if !internally_bound {
            invalid.push(label);
            continue;
        }
        let Some(total_notes) = prev_notes.checked_add(stored_note_count) else {
            invalid.push(label);
            continue;
        };
        *expected_generation += 1;
        expected_binding_state.insert(
            (work_id.0.to_string(), generation),
            hash.as_str().to_owned(),
        );
        // Audit every inherited notice, including captures omitted by bounded
        // reads. No native proposal objects are created when history is restored.
        let source_audit = load_work_item(connection, work_id).and_then(|item| {
            if record.project_id != item.project_id {
                return Err(StoreError::InvalidWorkProjection(
                    "restored record belongs to another project".into(),
                ));
            }
            crate::storage::work::validate_restored_source_notices_on(connection, &item, &record)
        });
        if let Err(error) = source_audit {
            invalid.push(format!("{label}:source_notice:{error}"));
        }
        let (correction, proof_failed) =
            match super::super::task_sync::reported::is_linked_correction_proof(connection, &record)
            {
                Ok(flag) => (flag, false),
                Err(
                    error @ (StoreError::InvalidWorkProjection(_)
                    | StoreError::InvalidWork(_)
                    | StoreError::InvalidStoredKey(_)),
                ) => {
                    invalid.push(format!("{label}:linked_correction_proof:{error}"));
                    (false, true)
                }
                Err(error) => return Err(error),
            };
        let is_local_record = reported.contains(hash.as_str()) || correction || proof_failed;
        let next_inherited = if is_local_record {
            saw_local.insert(work_id);
            prev_inherited
        } else {
            if saw_local.contains(&work_id) {
                invalid.push(format!("{label}:inherited_after_local"));
            }
            prev_inherited.saturating_add(1)
        };
        prev_episode_stats.insert(
            work_id,
            (
                next_inherited,
                generation,
                hash.clone(),
                expected_stats,
                total_notes,
            ),
        );
        if !reported.contains(hash.as_str()) && !correction && !proof_failed {
            latest.insert(work_id, (generation, hash, record));
        } else if correction && !proof_failed {
            latest_correction.insert(work_id, (generation, hash, record));
        }
    }

    let orphaned = if let Some(inventory) = inventory {
        inventory
            .work_restored_records
            .iter()
            .filter(|id| {
                !inventory.imported_evidence_ids.contains(*id)
                    && !projected_record_ids.contains(*id)
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        connection
            .prepare(
                "SELECT object.object_id FROM objects object
                 LEFT JOIN work_restored_records record
                   ON record.record_id = object.object_id
                 WHERE object.object_kind = 'work_restored_record'
                   AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record WHERE foreign_record.object_id=object.object_id)
                   AND record.record_id IS NULL
                 ORDER BY object.object_id",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for hash in orphaned {
        *checked += 1;
        invalid.push(format!("work_restored_record:{hash}:missing_projection"));
    }

    let mut load_origins = HashMap::<String, Option<crate::WorkGraphSnapshotLoadedEvent>>::new();
    for (work_id, (generation, anchor, record)) in latest {
        let stored_item = connection
            .query_row(
                "SELECT item_json FROM work_items WHERE work_id = ?1",
                [work_id.0.to_string()],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        let Some(stored_item) = stored_item else {
            invalid.push(format!("work_restored_record:{work_id:?}:missing_item"));
            continue;
        };
        let Ok(item) = serde_json::from_slice::<WorkItem>(&stored_item) else {
            invalid.push(format!("work_restored_record:{work_id:?}:invalid_item"));
            continue;
        };
        let has_native_history =
            latest_canonical_work_event_for_item_optional(connection, work_id)?.is_some();
        if !has_native_history {
            if item.schema_version != SCHEMA_VERSION
                || !crate::graph_snapshot::restored_item_basis_matches(
                    &record.item,
                    &record.project_id,
                    &item,
                )
                || record.item.prerequisites != record.relations.prerequisites
            {
                invalid.push(format!("work_restored_record:{work_id:?}:item_binding"));
                continue;
            }
            if item.created_by.source_tool.as_deref() == Some(super::super::task_sync::IMPORT_TOOL)
            {
                let (origin_anchor, origin_record) = match latest_correction.get(&work_id) {
                    Some((corr_gen, corr_hash, corr_record)) if *corr_gen > generation => {
                        (corr_hash, corr_record)
                    }
                    _ => (&anchor, &record),
                };
                match super::super::task_sync::validate_item_origin(
                    connection,
                    origin_anchor,
                    origin_record,
                    &item,
                ) {
                    Ok(true) => {}
                    Ok(false)
                    | Err(
                        StoreError::InvalidWork(_)
                        | StoreError::InvalidWorkProjection(_)
                        | StoreError::InvalidStoredKey(_)
                        | StoreError::ObjectKindMismatch { .. }
                        | StoreError::Json(_),
                    ) => {
                        invalid.push(format!("work_restored_record:{work_id:?}:import_origin"));
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                let load = match load_origins.entry(item.project_id.0.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let loaded = match super::super::super::graph_snapshot::work_graph_snapshot_load_origin_on(
                            connection,
                            &item.project_id,
                        ) {
                            Ok(origin) => Some(origin),
                            Err(
                                StoreError::InvalidWork(_)
                                | StoreError::InvalidWorkProjection(_)
                                | StoreError::InvalidStoredKey(_)
                                | StoreError::ObjectKindMismatch { .. }
                                | StoreError::Json(_),
                            ) => None,
                            Err(error) => return Err(error),
                        };
                        entry.insert(loaded)
                    }
                };
                let matches_load = load.as_ref().is_some_and(|load| {
                    item.created_by == load.actor
                        && item.created_at == load.loaded_at
                        && item.updated_at == load.loaded_at
                        && item.acceptance_bindings.is_empty()
                });
                if !matches_load {
                    invalid.push(format!("work_restored_record:{work_id:?}:load_attribution"));
                    continue;
                }
            }
        }
        work_items.insert(work_id.0.to_string(), serde_json::to_value(&item)?);

        let mut restored_basis = WorkRelationBasis {
            schema_version: SCHEMA_VERSION,
            prerequisite_ids: record.relations.prerequisites.clone(),
            active_blockers: Vec::with_capacity(record.relations.blockers.len()),
        };
        restored_basis.prerequisite_ids.sort_by_key(|id| id.0);
        for prerequisite in &restored_basis.prerequisite_ids {
            prerequisite_rows.insert(
                (work_id.0.to_string(), prerequisite.0.to_string()),
                anchor.as_str().to_owned(),
            );
        }
        for snapshot in record.relations.blockers {
            let blocker = crate::domain::WorkBlocker {
                blocker_id: snapshot.blocker_id,
                work_id: snapshot.work_id,
                kind: snapshot.kind,
                detail: snapshot.detail,
                created_by: snapshot.created_by,
                created_at: snapshot.created_at,
            };
            if blocker.work_id != work_id {
                invalid.push(format!("work_restored_record:{work_id:?}:blocker_binding"));
                continue;
            }
            let blocker_hash = CanonicalObject::freeze(&blocker)?.key().clone();
            restored_basis
                .active_blockers
                .push(WorkRelationBlockerBasis {
                    blocker_id: blocker.blocker_id.clone(),
                    blocker_hash,
                });
            blocker_rows.insert(
                blocker.blocker_id.clone(),
                ("active".into(), anchor.as_str().to_owned(), None),
            );
            blockers.insert(blocker.blocker_id.clone(), serde_json::to_value(blocker)?);
        }
        restored_basis
            .active_blockers
            .sort_by(|left, right| left.blocker_id.cmp(&right.blocker_id));
        relation_bases.insert(work_id, restored_basis);
    }

    // Verify incrementally maintained `work_restored_coverage` against canonical counts.
    let mut expected_coverage = HashMap::<String, i64>::new();
    for (work_id, &count) in &next_generation {
        if count > 0 {
            expected_coverage.insert(work_id.0.to_string(), count);
        }
    }
    let stored_coverage = connection
        .prepare(
            "SELECT work_id, row_count, valid_binding_count
             FROM work_restored_coverage
             ORDER BY work_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen_coverage = HashSet::with_capacity(stored_coverage.len());
    for (work_id, row_count, valid_binding_count) in stored_coverage {
        *checked += 1;
        seen_coverage.insert(work_id.clone());
        if expected_coverage.get(&work_id) != Some(&row_count) || valid_binding_count != row_count {
            invalid.push(format!("work_restored_coverage:{work_id}"));
        }
    }
    let mut missing_coverage: Vec<&String> = expected_coverage
        .keys()
        .filter(|work_id| !seen_coverage.contains(*work_id))
        .collect();
    missing_coverage.sort();
    for work_id in missing_coverage {
        *checked += 1;
        invalid.push(format!("work_restored_coverage:{work_id}"));
    }

    // Verify incrementally maintained `work_restored_binding_state` against canonical rows.
    let stored_binding_state = connection
        .prepare(
            "SELECT work_id, generation_index, record_id, is_valid
             FROM work_restored_binding_state
             ORDER BY work_id, generation_index",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen_binding_state = HashSet::with_capacity(stored_binding_state.len());
    for (work_id, generation_index, record_id, is_valid) in stored_binding_state {
        *checked += 1;
        let key = (work_id.clone(), generation_index);
        seen_binding_state.insert(key.clone());
        if expected_binding_state.get(&key) != Some(&record_id) || is_valid != 1 {
            invalid.push(format!(
                "work_restored_binding_state:{work_id}:{generation_index}"
            ));
        }
    }
    let mut missing_binding_state: Vec<&(String, i64)> = expected_binding_state
        .keys()
        .filter(|key| !seen_binding_state.contains(*key))
        .collect();
    missing_binding_state.sort();
    for (work_id, generation_index) in missing_binding_state {
        *checked += 1;
        invalid.push(format!(
            "work_restored_binding_state:{work_id}:{generation_index}"
        ));
    }
    Ok(prev_episode_stats)
}

#[allow(
    clippy::type_complexity,
    reason = "verifies durable episode bounds against canonical restored, completion, and lifecycle projections"
)]
fn verify_completion_episode_bounds(
    connection: &Connection,
    restored_episode_stats: &HashMap<
        WorkId,
        (
            i64,
            i64,
            ObjectId,
            super::super::query::RestoredEpisodeStats,
            i64,
        ),
    >,
    completion_rows: &HashMap<String, (String, String, String, serde_json::Value)>,
    latest_lifecycle_rows: &HashMap<String, (i64, i64, ObjectId)>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut expected = HashMap::<String, super::super::query::DurableEpisodeBounds>::new();
    for (work_id, (inherited_count, generation, record_id, stats, note_total)) in
        restored_episode_stats
    {
        expected.insert(
            work_id.0.to_string(),
            super::super::query::DurableEpisodeBounds {
                has_restored: true,
                inherited_restored_count: *inherited_count,
                latest_restored_generation: Some(*generation),
                latest_restored_record_id: Some(record_id.clone()),
                restored: Some(*stats),
                restored_note_total: *note_total,
                native_completed: 0,
                native_lifecycle_count: 0,
                latest_lifecycle_position: None,
                latest_lifecycle_event_id: None,
            },
        );
    }
    for (work_id, _, _, _) in completion_rows.values() {
        expected
            .entry(work_id.clone())
            .and_modify(|entry| entry.native_completed += 1)
            .or_insert(super::super::query::DurableEpisodeBounds {
                has_restored: false,
                inherited_restored_count: 0,
                latest_restored_generation: None,
                latest_restored_record_id: None,
                restored: None,
                restored_note_total: 0,
                native_completed: 1,
                native_lifecycle_count: 0,
                latest_lifecycle_position: None,
                latest_lifecycle_event_id: None,
            });
    }
    for (work_id, (lifecycle_count, position, event_id)) in latest_lifecycle_rows {
        expected
            .entry(work_id.clone())
            .and_modify(|entry| {
                entry.native_lifecycle_count = *lifecycle_count;
                entry.latest_lifecycle_position = Some(*position);
                entry.latest_lifecycle_event_id = Some(event_id.clone());
            })
            .or_insert(super::super::query::DurableEpisodeBounds {
                has_restored: false,
                inherited_restored_count: 0,
                latest_restored_generation: None,
                latest_restored_record_id: None,
                restored: None,
                restored_note_total: 0,
                native_completed: 0,
                native_lifecycle_count: *lifecycle_count,
                latest_lifecycle_position: Some(*position),
                latest_lifecycle_event_id: Some(event_id.clone()),
            });
    }
    let stored = connection
        .prepare(
            "SELECT work_id, has_restored, inherited_restored_count,
                    latest_restored_generation, latest_restored_record_id,
                    max_explicit_episode, untagged_episode_slots, restored_note_total,
                    native_completed, native_lifecycle_count,
                    latest_lifecycle_position, latest_lifecycle_event_id
             FROM work_completion_episode_bounds
             ORDER BY work_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::with_capacity(stored.len());
    for (
        work_id,
        has_restored,
        inherited_restored_count,
        latest_restored_generation,
        raw_record_id,
        max_explicit_episode,
        untagged_episode_slots,
        restored_note_total,
        native_completed,
        native_lifecycle_count,
        latest_lifecycle_position,
        raw_lifecycle_event_id,
    ) in stored
    {
        *checked += 1;
        seen.insert(work_id.clone());
        let canonical_id =
            parse_work_id(&work_id).is_ok_and(|parsed| parsed.0.to_string() == work_id);
        let parsed_record_id = match raw_record_id {
            Some(raw) => {
                if let Some(id) = ObjectId::from_stored(raw) {
                    Some(id)
                } else {
                    invalid.push(format!("work_completion_episode_bounds:{work_id}"));
                    continue;
                }
            }
            None => None,
        };
        let parsed_lifecycle_event_id = match raw_lifecycle_event_id {
            Some(raw) => {
                if let Some(id) = ObjectId::from_stored(raw) {
                    Some(id)
                } else {
                    invalid.push(format!("work_completion_episode_bounds:{work_id}"));
                    continue;
                }
            }
            None => None,
        };
        let bounds = super::super::query::DurableEpisodeBounds {
            has_restored,
            inherited_restored_count,
            latest_restored_generation,
            latest_restored_record_id: parsed_record_id,
            restored: has_restored.then_some(super::super::query::RestoredEpisodeStats {
                max_explicit_episode,
                untagged_episode_slots,
            }),
            restored_note_total,
            native_completed,
            native_lifecycle_count,
            latest_lifecycle_position,
            latest_lifecycle_event_id: parsed_lifecycle_event_id,
        };
        if !canonical_id || expected.get(&work_id) != Some(&bounds) {
            invalid.push(format!("work_completion_episode_bounds:{work_id}"));
        }
    }
    let mut missing: Vec<&String> = expected
        .keys()
        .filter(|work_id| !seen.contains(*work_id))
        .collect();
    missing.sort();
    for work_id in missing {
        *checked += 1;
        invalid.push(format!("work_completion_episode_bounds:{work_id}"));
    }
    Ok(())
}

fn verify_native_completion_counts(
    connection: &Connection,
    completion_rows: &HashMap<String, (String, String, String, serde_json::Value)>,
    latest_lifecycle_rows: &HashMap<String, (i64, i64, ObjectId)>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut expected = HashMap::<String, (i64, i64, Option<i64>, Option<ObjectId>)>::new();
    for (work_id, _, _, _) in completion_rows.values() {
        expected
            .entry(work_id.clone())
            .and_modify(|(count, _, _, _)| *count += 1)
            .or_insert((1, 0, None, None));
    }
    for (work_id, (lifecycle_count, position, event_id)) in latest_lifecycle_rows {
        expected
            .entry(work_id.clone())
            .and_modify(|(_, count, pos, id)| {
                *count = *lifecycle_count;
                *pos = Some(*position);
                *id = Some(event_id.clone());
            })
            .or_insert((0, *lifecycle_count, Some(*position), Some(event_id.clone())));
    }
    let stored = connection
        .prepare(
            "SELECT work_id, native_completed, native_lifecycle_count,
                    latest_lifecycle_position, latest_lifecycle_event_id
             FROM work_native_completion_counts
             ORDER BY work_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::with_capacity(stored.len());
    for (work_id, count, lifecycle_count, position, raw_event_id) in stored {
        *checked += 1;
        seen.insert(work_id.clone());
        let parsed_event_id = match raw_event_id {
            Some(raw) => {
                if let Some(id) = ObjectId::from_stored(raw) {
                    Some(id)
                } else {
                    invalid.push(format!("work_native_completion_counts:{work_id}"));
                    continue;
                }
            }
            None => None,
        };
        if expected.get(&work_id) != Some(&(count, lifecycle_count, position, parsed_event_id)) {
            invalid.push(format!("work_native_completion_counts:{work_id}"));
        }
    }
    let mut missing: Vec<&String> = expected
        .keys()
        .filter(|work_id| !seen.contains(*work_id))
        .collect();
    missing.sort();
    for work_id in missing {
        *checked += 1;
        invalid.push(format!("work_native_completion_counts:{work_id}"));
    }
    Ok(())
}

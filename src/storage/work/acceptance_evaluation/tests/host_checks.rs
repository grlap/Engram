//! Historical stored checks and source records used to exercise surviving readers.
//! Fixtures install canonical data directly; no turn-admission protocol runs.

use super::*;

impl HostSession {
    /// One mutation turn: an optional source change plus an optional
    /// host-observed check. Returns the minted verification evidence ides.
    pub(super) fn install_checks(
        &mut self,
        store: &mut SqliteStore,
        source_changed: bool,
        check: Option<(VerificationKind, ExecutionOutcome)>,
        second: i64,
    ) -> Vec<ObjectId> {
        self.install_check_batch(store, source_changed, check.as_slice(), second)
    }

    /// One mutation turn: an optional source change plus host-observed
    /// checks in order, all on the current basis and sharing one environment
    /// record, as a host reports several checks of one turn. Returns the
    /// minted verification evidence ids in order.
    pub(super) fn install_check_batch(
        &mut self,
        store: &mut SqliteStore,
        source_changed: bool,
        checks: &[(VerificationKind, ExecutionOutcome)],
        second: i64,
    ) -> Vec<ObjectId> {
        self.install_check_commands(store, source_changed, checks, second, None)
    }

    /// A host may repeat the same command on different source revisions.
    /// Callers without explicit commands retain the existing per-turn keys.
    pub(super) fn install_check_commands(
        &mut self,
        store: &mut SqliteStore,
        source_changed: bool,
        checks: &[(VerificationKind, ExecutionOutcome)],
        second: i64,
        commands: Option<&[ObjectId]>,
    ) -> Vec<ObjectId> {
        if let Some(commands) = commands {
            assert_eq!(commands.len(), checks.len(), "one fingerprint per command");
        }
        let grant = self.historical_capture();

        let mut observations = Vec::new();
        if source_changed {
            observations.push(ExecutionObservationInput {
                observation_id: self.key("source-mutation"),
                action_fingerprint: ObjectId::from_canonical_bytes(
                    self.key("write src").as_bytes(),
                ),
                effect: EffectClass::MutateLocal,
                outcome: ExecutionOutcome::Succeeded,
                source_changed: true,
                reported_source_change: None,
                source_basis: Some(self.basis.clone()),
                observed_at: Some(at(second + 1)),
            });
        }
        let mut verifications = Vec::new();
        let mut environments = Vec::new();
        for (index, (kind, outcome)) in checks.iter().copied().enumerate() {
            let observation_id = if index == 0 {
                self.key("check")
            } else {
                self.key(&format!("check-{index}"))
            };
            observations.push(ExecutionObservationInput {
                observation_id: observation_id.clone(),
                action_fingerprint: commands.map_or_else(
                    || {
                        ObjectId::from_canonical_bytes(
                            self.key(&format!("run check {index}")).as_bytes(),
                        )
                    },
                    |commands| commands[index].clone(),
                ),
                effect: EffectClass::MutateLocal,
                outcome,
                source_changed: false,
                reported_source_change: None,
                source_basis: Some(self.basis.clone()),
                observed_at: Some(at(second + 1)),
            });
            verifications.push(VerificationEvidenceInput {
                applicability: self.applicability.clone(),
                producer_observation: ExecutionObservationReference::ObservationId {
                    observation_id,
                },
                check_kind: kind,
                environment: Some(EnvironmentEvidenceReference::Index { index: 0 }),
                summary: Some("host observed the check".into()),
                refs: vec!["command:check".into()],
            });
        }
        if !checks.is_empty() {
            let components = EnvironmentComponents {
                toolchain: "rustc-test".into(),
                sandbox: Some("test-host-sandbox".into()),
                workspace_id: self.basis.workspace_id.clone(),
                capability_map_revision: 1,
            };
            environments.push(EnvironmentEvidenceInput {
                source_basis: self.basis.clone(),
                environment_fingerprint: CanonicalObject::freeze(&components)
                    .expect("freeze environment components")
                    .key()
                    .clone(),
                components: Some(components),
                observed_at: at(second + 1),
            });
        }
        let checkpointed = append_historical_capture(
            store,
            &grant,
            &observations,
            &verifications,
            &environments,
            at(second + 2),
        )
        .expect("checkpoint host turn with evidence");
        crate::host::id_contract::assert_host_ids(&checkpointed);
        let receipt = checkpointed;
        receipt.verification_evidence.clone()
    }
}

/// Every obligation row on `run`, every contribution of its root, and the
/// bytes of `seal`, as stored: what a late record must leave unchanged.
fn closed_state(
    store: &SqliteStore,
    run: WorkRunId,
    seal: &ObjectId,
) -> (Vec<crate::storage::WorkObligationRecord>, String, Vec<u8>) {
    let obligations = store.work_run_obligations(run).expect("stored obligations");
    let run = load_work_run(&store.connection, run).expect("run");
    let root =
        crate::storage::work::query::load_root_execution(&store.connection, run.root_execution_id)
            .expect("root execution");
    let seal_bytes: Vec<u8> = store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [seal.as_str()],
            |row| row.get(0),
        )
        .expect("seal bytes");
    (obligations, format!("{root:?}"), seal_bytes)
}

// A turn begun while the run was live and checkpointed after the run
// completed reports a source change and a check. The late records are kept
// under their original binding and the turn closes, but they open no
// obligation, satisfy none and change neither the root's contributors nor its
// contributions; the seal is untouched and an exact replay returns the same
// receipt. A source change on the live run, before completion, still opens
// its obligation.
#[test]
fn a_late_checkpoint_on_a_completed_run_is_audit_only() {
    let mut fixture = fixture("project-late-checkpoint");
    let claim = fixture.claim.clone();
    let mut host = HostSession::bind(&mut fixture.store, &fixture.work.clone(), &claim, 5);
    // On the live run, a source change opens its obligation.
    let opened_before = fixture
        .store
        .work_run_obligations(claim.run_id)
        .expect("obligations")
        .len();
    host.install_checks(&mut fixture.store, true, None, 10);
    let live = fixture
        .store
        .work_run_obligations(claim.run_id)
        .expect("obligations");
    assert_eq!(
        live.len(),
        opened_before + 1,
        "a live source change opens an obligation"
    );

    // A turn begun while the run is live...
    let grant = host.historical_capture();

    // ...outlives the run's completion.
    let current = fixture
        .store
        .get_work_item(fixture.work.work_id)
        .expect("item");
    let sealed = checkpoint_then_complete(
        &mut fixture.store,
        &current,
        &claim,
        "runner",
        std::slice::from_ref(&fixture.evidence),
        true,
        None,
        "complete-before-late-turn",
        22,
    )
    .expect("complete");
    let seal = load_work_run(&fixture.store.connection, claim.run_id)
        .expect("run")
        .completion_seal
        .expect("a sealed run");
    // A store written before this guard may already hold an obligation a
    // late change opened on the finished run; a late check must not satisfy
    // it either.
    fixture.store.append_late_source_change_fixture(
        fixture.work.work_id,
        &claim,
        "historical-change",
        at(22),
        &host.basis.source_revision.clone(),
    );
    let before = closed_state(&fixture.store, claim.run_id, &seal);
    assert!(
        before
            .0
            .iter()
            .any(|row| row.state == crate::domain::WorkObligationState::Open),
        "an open historical obligation is present"
    );

    // The begun turn now reports a genuine source change, to a revision the
    // run has not seen, and a check of it.
    let late_basis = ExecutionSourceBasis {
        source_revision: "content-revision-late".into(),
        ..host.basis.clone()
    };
    let observations = vec![
        ExecutionObservationInput {
            observation_id: host.key("late-change"),
            action_fingerprint: ObjectId::from_canonical_bytes(b"write src late"),
            effect: EffectClass::MutateLocal,
            outcome: ExecutionOutcome::Succeeded,
            source_changed: true,
            reported_source_change: None,
            source_basis: Some(late_basis.clone()),
            observed_at: Some(at(23)),
        },
        ExecutionObservationInput {
            observation_id: host.key("late-check"),
            action_fingerprint: ObjectId::from_canonical_bytes(b"run tests late"),
            effect: EffectClass::MutateLocal,
            outcome: ExecutionOutcome::Succeeded,
            source_changed: false,
            reported_source_change: None,
            source_basis: Some(late_basis.clone()),
            observed_at: Some(at(23)),
        },
    ];
    let verifications = vec![VerificationEvidenceInput {
        applicability: None,
        producer_observation: ExecutionObservationReference::ObservationId {
            observation_id: host.key("late-check"),
        },
        check_kind: VerificationKind::Test,
        environment: Some(EnvironmentEvidenceReference::Index { index: 0 }),
        summary: Some("host observed a late check".into()),
        refs: vec!["command:test".into()],
    }];
    let environments = vec![host.environment(&late_basis.source_revision, 22)];
    let checkpoint = |store: &mut SqliteStore, _key: &str| {
        append_historical_capture(
            store,
            &grant,
            &observations,
            &verifications,
            &environments,
            at(24),
        )
        .expect("checkpoint the late turn")
    };
    let late_key = host.key("late-checkpoint");
    let first = checkpoint(&mut fixture.store, &late_key);
    let receipt = &first;
    assert_eq!(receipt.execution_observations.len(), 2);
    assert_eq!(receipt.verification_evidence.len(), 1);
    assert_eq!(receipt.environment_evidence.len(), 1);

    // Audit kept under the original binding, never rebound to another run,
    // with the source change recorded as a change at its new revision.
    let stored: Vec<crate::domain::ExecutionObservation> = receipt
        .execution_observations
        .iter()
        .map(|observation| {
            crate::storage::work::load_typed_work_object(
                &fixture.store.connection,
                observation,
                "execution_observation",
            )
            .expect("the late observation")
        })
        .collect();
    for observation in &stored {
        assert_eq!(observation.binding.run_id, claim.run_id);
        assert_eq!(observation.grant_id, grant.capture_id);
    }
    let change = stored
        .iter()
        .find(|observation| observation.observation_id == host.key("late-change"))
        .expect("the late change");
    assert!(
        change.source_changed,
        "the late change is recorded as a change"
    );
    assert_eq!(change.source_basis.as_ref(), Some(&late_basis));
    let check: VerificationEvidence = crate::storage::work::load_typed_work_object(
        &fixture.store.connection,
        &receipt.verification_evidence[0],
        "verification_evidence",
    )
    .expect("the late check");
    assert_eq!(check.binding.run_id, claim.run_id);

    // No obligation opened or satisfied, no root accounting changed, and the
    // seal is untouched.
    assert_eq!(closed_state(&fixture.store, claim.run_id, &seal), before);
    assert_eq!(
        load_work_run(&fixture.store.connection, claim.run_id)
            .expect("run")
            .completion_seal,
        Some(seal.clone())
    );
    let _ = sealed;
    // The integrity check accepts the late change without an obligation,
    // and the historical one with its full set.
    let report = fixture.store.verify_all().expect("integrity report");
    assert!(
        report.invalid_work_records.is_empty(),
        "{:?}",
        report.invalid_work_records
    );

    // Core inspect lists the run's obligations as before: none from the late
    // turn.
    let service = crate::work_service::LocalWorkService::new(
        fixture.directory.path().join("engram.sqlite3"),
        fixture.work.project_id.clone(),
        "inspector".into(),
        SessionId("late-checkpoint-inspector".into()),
        Some("protocol-test".into()),
    );
    let inspected = service
        .work_inspect(&fixture.work.work_id.0.to_string(), at(25))
        .expect("inspect");
    let listed: Vec<_> = inspected
        .view()
        .obligation_page
        .items
        .iter()
        .map(|item| item.obligation_id)
        .collect();
    let stored: Vec<_> = before
        .0
        .iter()
        .map(|row| row.obligation.obligation_id)
        .collect();
    assert!(
        listed.iter().all(|id| stored.contains(id)),
        "inspect lists no obligation the late turn opened: {listed:?}"
    );
    assert!(inspected.view().obligation_page.historical);
    assert_eq!(inspected.view().obligation_page.open_total, Some(0));

    // The allowance covers only what was recorded after the seal: doctor still
    // flags a live change's obligation lost from the projection.
    let live_obligation = live.last().expect("the live obligation");
    fixture
        .store
        .connection
        .execute(
            "DELETE FROM work_run_obligations WHERE obligation_id = ?1",
            [live_obligation.obligation.obligation_id.0.to_string()],
        )
        .expect("drop the live obligation row");
    let report = fixture.store.verify_all().expect("integrity report");
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.ends_with(":missing_definition")),
        "{:?}",
        report.invalid_work_records
    );
}

/// A sealed run with two source changes a host reported after the seal, which
/// opened no obligation, read back cleanly. Returns the fixture, the run and
/// its seal.
fn sealed_run_with_a_late_change(project: &str) -> (Fixture, WorkRunId, ObjectId) {
    let mut fixture = fixture(project);
    let claim = fixture.claim.clone();
    let mut host = HostSession::bind(&mut fixture.store, &fixture.work.clone(), &claim, 5);
    let grant = host.historical_capture();

    let current = fixture
        .store
        .get_work_item(fixture.work.work_id)
        .expect("item");
    checkpoint_then_complete(
        &mut fixture.store,
        &current,
        &claim,
        "runner",
        std::slice::from_ref(&fixture.evidence),
        true,
        None,
        "complete-before-late-change",
        22,
    )
    .expect("complete");
    let late: Vec<ExecutionObservationInput> = ["late-change", "later-change"]
        .into_iter()
        .map(|change| ExecutionObservationInput {
            observation_id: host.key(change),
            action_fingerprint: ObjectId::from_canonical_bytes(change.as_bytes()),
            effect: EffectClass::MutateLocal,
            outcome: ExecutionOutcome::Succeeded,
            source_changed: true,
            reported_source_change: None,
            source_basis: Some(ExecutionSourceBasis {
                source_revision: format!("content-revision-{change}"),
                ..host.basis.clone()
            }),
            observed_at: Some(at(23)),
        })
        .collect();
    let checkpointed =
        append_historical_capture(&mut fixture.store, &grant, &late, &[], &[], at(24))
            .expect("checkpoint the late change");
    assert_eq!(checkpointed.execution_observations.len(), late.len());
    let seal = load_work_run(&fixture.store.connection, claim.run_id)
        .expect("run")
        .completion_seal
        .expect("a sealed run");
    fixture
        .store
        .work_run_obligations(claim.run_id)
        .expect("a late change without an obligation reads cleanly");
    (fixture, claim.run_id, seal)
}

// Doctor reports missing or undecodable seal and run-row damage, while a
// SQLite failure reading the run or its seal during obligation audit propagates
// as `StoreError::Sqlite` rather than being misreported as a missing obligation.
#[test]
fn a_storage_failure_reading_the_seal_is_reported_as_itself() {
    let storage = |result: Result<Vec<crate::storage::WorkObligationRecord>, StoreError>| {
        assert!(matches!(&result, Err(StoreError::Sqlite(_))), "{result:?}");
    };
    let audit = |store: &SqliteStore, run: WorkRunId| {
        crate::storage::work::completion::audit_work_obligation_records_with_filter_on(
            &store.connection,
            run,
            None,
            None,
        )
    };
    let doctor_unhealthy = |store: &SqliteStore, label: &str| {
        let report = store
            .verify_all()
            .unwrap_or_else(|error| panic!("doctor reports {label} instead of failing: {error}"));
        assert!(!report.is_healthy(), "{label}: {report:?}");
    };

    let (fixture, _run, seal) = sealed_run_with_a_late_change("project-seal-undecodable");
    assert!(fixture.store.verify_all().unwrap().is_healthy());
    fixture
        .store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = CAST('not a seal' AS BLOB) WHERE object_id = ?1",
            [seal.as_str()],
        )
        .expect("garble the seal");
    doctor_unhealthy(&fixture.store, "undecodable seal");

    let (fixture, _run, seal) = sealed_run_with_a_late_change("project-seal-missing");
    fixture
        .store
        .connection
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM objects WHERE object_id = '{seal}';
             PRAGMA foreign_keys = ON;"
        ))
        .expect("drop the seal");
    doctor_unhealthy(&fixture.store, "missing seal");

    // A run row whose JSON lacks a field its columns bind is reported by doctor
    // instead of failing the audit.
    let (fixture, run, _) = sealed_run_with_a_late_change("project-run-damaged");
    fixture
        .store
        .connection
        .execute(
            "UPDATE work_runs SET run_json = CAST(json_remove(run_json, '$.generation') AS BLOB)
             WHERE run_id = ?1",
            [run.0.to_string()],
        )
        .expect("damage the run row");
    doctor_unhealthy(&fixture.store, "damaged run row");

    // Reading the seal's row fails in SQLite itself: a temporary view shadows
    // the objects table on this connection and raises an error for that row
    // alone, so every other record still reads. The earlier reads of the run's
    // feed select observations and obligations by kind, so they never reach
    // the seal's row.
    let (fixture, run, seal) = sealed_run_with_a_late_change("project-seal-unreadable");
    fixture
        .store
        .connection
        .execute_batch(&format!(
            "CREATE TEMP VIEW objects AS
             SELECT object_id, object_kind,
                    CASE WHEN object_id = '{seal}' THEN json('the seal cannot be read')
                         ELSE canonical_json END AS canonical_json,
                    created_at
             FROM main.objects;"
        ))
        .expect("shadow the seal's row");
    storage(audit(&fixture.store, run));

    // The run itself cannot be read: its table is gone.
    let (fixture, run, _) = sealed_run_with_a_late_change("project-run-unreadable");
    fixture
        .store
        .connection
        .execute_batch("ALTER TABLE work_runs RENAME TO work_runs_unreadable")
        .expect("hide the runs table");
    storage(audit(&fixture.store, run));
}

// Doctor checks every source change against the obligations it should have
// opened, and for a finished run that needs the run's sealed cut. It reads
// that cut once per run, not once per change, and the report is the same:
// the late change without an obligation is accepted.
#[test]
fn doctor_reads_a_finished_runs_cut_once_however_many_changes_it_holds() {
    let (fixture, run, _) = sealed_run_with_a_late_change("project-doctor-cut-once");
    let changes_per_run: Vec<(String, i64)> = fixture
        .store
        .connection
        .prepare(
            "SELECT entry.feed_id, COUNT(*)
             FROM work_feed_entries entry
             JOIN objects object ON object.object_id = entry.object_id
             WHERE entry.feed_kind = 'run_execution'
               AND entry.object_kind = 'execution_observation'
               AND json_extract(object.canonical_json, '$.source_changed') = 1
             GROUP BY entry.feed_id",
        )
        .expect("count source changes")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("source change rows")
        .collect::<Result<_, _>>()
        .expect("source changes");
    let on_this_run = changes_per_run
        .iter()
        .find(|(feed, _)| *feed == run.0.to_string())
        .map_or(0, |(_, count)| *count);
    assert!(
        on_this_run >= 2,
        "the sealed run holds two changes after its seal: {changes_per_run:?}"
    );

    crate::storage::work::reset_doctor_finished_run_cut_reads();
    let report = fixture.store.verify_all().expect("integrity report");
    assert!(
        report.invalid_work_records.is_empty(),
        "{:?}",
        report.invalid_work_records
    );
    assert_eq!(
        crate::storage::work::doctor_finished_run_cut_reads(),
        changes_per_run.len(),
        "one cut read per run with source changes: {changes_per_run:?}"
    );
}

mod resolution_writers {
    use super::*;
    use crate::domain::{WaiveWorkObligationRequest, WorkObligationState};

    fn bound_run(kind: VerificationKind) -> (SqliteStore, WorkItem, WorkClaim) {
        let mut store = SqliteStore::open_in_memory().expect("store");
        let mut request = root_request("resolution-writers", "bound-root", 1);
        request.acceptance = vec!["verify the source".into()];
        request.acceptance_bindings = vec![crate::domain::AcceptanceBinding {
            criterion: 1,
            requirement: crate::domain::VerificationRequirement {
                check_kind: kind,
                check_fingerprint: None,
            },
        }];
        let work = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .expect("bound work");
        let claim = claim(&mut store, &work, "runner", "claim", 2, 3_600);
        (store, work, claim)
    }

    // Lose only the terminal projection; its canonical resolution and feed
    // membership remain. Returns the canonical resolution id.
    fn lose_resolution(store: &SqliteStore, run_id: WorkRunId) -> ObjectId {
        let records = store.work_run_obligations(run_id).expect("obligations");
        assert_eq!(records.len(), 1);
        let resolution_id = records[0]
            .resolution_id
            .clone()
            .expect("terminal resolution id");
        assert_eq!(
            store
                .connection
                .execute(
                    "UPDATE work_run_obligations SET state = 'open', resolution_id = NULL,
                         resolution_kind = NULL, evidence_id = NULL, resolved_at_ms = NULL
                     WHERE obligation_id = ?1",
                    [records[0].obligation.obligation_id.0.to_string()],
                )
                .expect("lose terminal projection"),
            1
        );
        resolution_id
    }

    fn assert_doctor_diagnoses_lost_resolution(store: &SqliteStore, resolution_id: &ObjectId) {
        let report = store.verify_all().expect("doctor still diagnoses damage");
        let expected = format!("work_obligation_resolution:{resolution_id}:missing_projection");
        assert!(
            !report.is_healthy()
                && report
                    .invalid_work_records
                    .iter()
                    .any(|record| record == &expected),
            "expected {expected}, got {report:?}"
        );
    }

    fn checkpoint_check(
        host: &HostSession,
        store: &mut SqliteStore,
        grant: &HistoricalCapture,
        kind: VerificationKind,
        key: &str,
        second: i64,
    ) -> Result<HistoricalEvidenceBatch, StoreError> {
        let components = EnvironmentComponents {
            toolchain: "rustc-test".into(),
            sandbox: Some("test-host-sandbox".into()),
            workspace_id: host.basis.workspace_id.clone(),
            capability_map_revision: 1,
        };
        append_historical_capture(
            store,
            grant,
            &[ExecutionObservationInput {
                observation_id: key.into(),
                action_fingerprint: ObjectId::from_canonical_bytes(key.as_bytes()),
                effect: EffectClass::MutateLocal,
                outcome: ExecutionOutcome::Succeeded,
                source_changed: false,
                reported_source_change: None,
                source_basis: Some(host.basis.clone()),
                observed_at: Some(at(second)),
            }],
            &[VerificationEvidenceInput {
                applicability: None,
                producer_observation: ExecutionObservationReference::ObservationId {
                    observation_id: key.into(),
                },
                check_kind: kind,
                environment: Some(EnvironmentEvidenceReference::Index { index: 0 }),
                summary: Some("host observed a successful check".into()),
                refs: vec![format!("command:{key}")],
            }],
            &[EnvironmentEvidenceInput {
                source_basis: host.basis.clone(),
                environment_fingerprint: CanonicalObject::freeze(&components)
                    .expect("environment")
                    .key()
                    .clone(),
                components: Some(components),
                observed_at: at(second),
            }],
            at(second),
        )
    }

    #[test]
    fn doctor_diagnoses_lost_terminal_projection_after_checkpoint_satisfaction() {
        for kind in [VerificationKind::Test, VerificationKind::Build] {
            let (mut store, work, claim) = bound_run(kind);
            let mut host = HostSession::bind(&mut store, &work, &claim, 3);
            let first = host.historical_capture();

            let admitted = checkpoint_check(&host, &mut store, &first, kind, "first-check", 9)
                .expect("intact checkpoint");
            assert_eq!(admitted.verification_evidence.len(), 1);
            assert_eq!(
                store.work_run_obligations(claim.run_id).expect("satisfied")[0].state,
                WorkObligationState::Satisfied
            );
            assert!(store.verify_all().expect("healthy").is_healthy());
            let resolution_id = lose_resolution(&store, claim.run_id);
            assert_doctor_diagnoses_lost_resolution(&store, &resolution_id);
        }
    }

    #[test]
    fn doctor_diagnoses_lost_terminal_projection_after_waiver() {
        let (mut store, _work, claim) = bound_run(VerificationKind::Test);
        let obligation = store
            .work_run_obligations(claim.run_id)
            .expect("open")
            .remove(0);
        let request = WaiveWorkObligationRequest {
            obligation_id: obligation.obligation.obligation_id,
            expected_definition: obligation.definition_id,
            waived_by: "runner".into(),
            reason: "explicit bounded waiver".into(),
            actor: actor("runner"),
            idempotency_key: "original-waiver".into(),
            waived_at: at(3),
        };
        let admitted = store
            .waive_work_obligation(&request, &DevelopmentNoopRedactor)
            .expect("intact waiver");
        let before = test_database_shape_snapshot(&store.connection).expect("intact snapshot");
        assert_eq!(
            store
                .waive_work_obligation(&request, &DevelopmentNoopRedactor)
                .expect("committed replay on intact store"),
            admitted
        );
        assert_eq!(
            test_database_shape_snapshot(&store.connection).unwrap(),
            before
        );
        assert!(store.verify_all().expect("healthy").is_healthy());
        let resolution_id = lose_resolution(&store, claim.run_id);
        assert_doctor_diagnoses_lost_resolution(&store, &resolution_id);
    }
}

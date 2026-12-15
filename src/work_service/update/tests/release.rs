use super::*;

#[test]
fn core_committed_release_recovery_keeps_the_recorded_waiver() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("committed-release".into());
    let session = SessionId("committed-release-session".into());
    let service = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        session.clone(),
        Some("protocol-test".into()),
    );
    let root = proposed_root(
        service
            .work_propose(
                root_input("Released before any work", "release-root"),
                at(0),
            )
            .expect("root"),
    );
    service
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: String::new(),
            },
            at(1),
        )
        .expect("claim");
    let input = WorkUpdateInput::Release {
        reason: "redirected before any work".into(),
        waiver_reason: Some("redirected before any work".into()),
        idempotency_key: "committed-release".into(),
    };

    // Commit the core release under the protocol attempt, then stop before
    // the attempt records its receipt, as an interrupted process would.
    let mut store = SqliteStore::open(&database).expect("store");
    let basis = service
        .protocol_basis(&store, true, false, None, at(2))
        .expect("basis");
    let intent = service.protocol_intent(&input);
    store
        .begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
            project_id: &project,
            session_id: &session,
            operation: "work_update:release",
            idempotency_key: "committed-release",
            intent: &intent,
            basis: &basis,
            now: at(2),
        })
        .expect("begin durable attempt");
    let work = basis.focused_work.clone().expect("focus");
    let claim = basis.claim.clone().expect("live claim");
    let committed = store
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: work.revision,
                holder: session.clone(),
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                reason: "redirected before any work".into(),
                waiver_reason: Some("redirected before any work".into()),
                actor: service.actor("work_update", "release ambient local work"),
                idempotency_key: service
                    .core_operation_key("work_update:release", "committed-release", "release_work")
                    .expect("scoped operation key"),
                released_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("commit core release without protocol result");
    assert_eq!(committed.waiver_recorded, Some(true));
    drop(store);

    let recovered = service
        .work_update(input.clone(), at(3))
        .expect("recover core-committed release");
    assert_eq!(recovered.operation, "release");
    assert_eq!(recovered.receipt.work_id, root.work_id);
    assert_eq!(
        recovered.receipt.result["waiver_recorded"],
        serde_json::json!(true)
    );
    let replayed = service
        .work_update(input, at(4))
        .expect("replay exact protocol result");
    assert_eq!(
        serde_json::to_vec(&replayed).expect("serialize replay"),
        serde_json::to_vec(&recovered).expect("serialize recovery")
    );
}

#[test]
fn operator_claim_transfer_refuses_an_in_flight_holder_note() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("operator-transfer".into());
    let service = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        SessionId("former-holder".into()),
        None,
    );
    let work = proposed_root(
        service
            .work_propose(root_input("Stop the holder", "root"), at(0))
            .unwrap(),
    );
    service
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: String::new(),
            },
            at(1),
        )
        .unwrap();
    let mut operator = SqliteStore::open(&database).unwrap();
    let claim = operator.current_work_claim(work.work_id).unwrap().unwrap();
    let pending = [
        WorkUpdateInput::Revise {
            patch: WorkRevisionPatch {
                title: Some("Former holder edit".into()),
                ..Default::default()
            },
            idempotency_key: "revise".into(),
        },
        WorkUpdateInput::Release {
            reason: "finished".into(),
            waiver_reason: None,
            idempotency_key: "release".into(),
        },
        WorkUpdateInput::Checkpoint {
            summary: "progress".into(),
            evidence: None,
            idempotency_key: "checkpoint".into(),
        },
        WorkUpdateInput::Evidence {
            summary: "finding".into(),
            refs: vec![],
            attach: None,
            idempotency_key: "evidence".into(),
        },
    ];
    let basis = service
        .protocol_basis(&operator, true, false, None, at(2))
        .unwrap();
    for input in &pending {
        let (name, _, key) = update_metadata(input);
        operator
            .begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
                project_id: &project,
                session_id: &claim.holder,
                operation: &format!("work_update:{name}"),
                idempotency_key: key,
                intent: &service.protocol_intent(input),
                basis: &basis,
                now: at(2),
            })
            .unwrap();
    }
    let successor_actor = LocalWorkService::new(
        database,
        project.clone(),
        "worker".into(),
        SessionId("successor".into()),
        None,
    )
    .actor("test", "revise after transfer");
    let former_actor = service.actor("test", "retry admitted planning edit");
    crate::work_service::before_note_capture(move || {
        let transfer = operator
            .transfer_work_claim(
                &crate::domain::TransferWorkClaimRequest {
                    project_id: project,
                    work_id: claim.work_id,
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    claim_revision: claim.revision,
                    successor: Some(SessionId("successor".into())),
                    by: "operator".into(),
                    reason: "TermAl provider pause confirmed".into(),
                    idempotency_key: "transfer".into(),
                },
                || at(2),
                &DevelopmentNoopRedactor,
            )
            .expect("operator transfer");
        let successor = transfer.successor.unwrap();
        operator
            .revise_work(
                &ReviseWorkRequest {
                    work_id: successor.work_id,
                    expected_revision: successor.accepted_work_revision,
                    patch: WorkRevisionPatch {
                        title: Some("Revised by successor".into()),
                        ..Default::default()
                    },
                    authority: WorkPlanningAuthority::Claim {
                        run_id: successor.run_id,
                        holder: successor.holder,
                        claim_id: successor.claim_id,
                        claim_fence: successor.fence,
                    },
                    actor: successor_actor,
                    idempotency_key: "revise-after-transfer".into(),
                    updated_at: at(3),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let stale = ReviseWorkRequest {
            work_id: claim.work_id,
            expected_revision: claim.accepted_work_revision,
            patch: WorkRevisionPatch {
                title: Some("Old revision".into()),
                ..Default::default()
            },
            authority: WorkPlanningAuthority::Claim {
                run_id: claim.run_id,
                holder: claim.holder,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
            },
            actor: former_actor,
            idempotency_key: "old-writer".into(),
            updated_at: at(4),
        };
        let error = operator
            .revise_work(&stale, &DevelopmentNoopRedactor)
            .unwrap_err()
            .to_string();
        assert!(error.contains(transfer.release_event.as_str()), "{error}");
    });
    let error = service
        .work_note_on(Some(&work.short_ref), "stale holder note", &[], at(3))
        .unwrap_err()
        .to_string();
    assert!(error.contains("operator claim transfer"), "{error}");
    assert!(error.contains("release event"), "{error}");
    for input in pending {
        let error = service.work_update(input, at(4)).unwrap_err().to_string();
        assert!(
            error.contains("TermAl provider pause confirmed") && error.contains("release event"),
            "{error}"
        );
    }
}

#[test]
fn operator_claim_transfer_refuses_stale_pending_done_after_round_trip_recovery() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("operator-transfer-round-trip".into());
    let holder_a = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        SessionId("holder-a".into()),
        None,
    );
    let work = proposed_root(
        holder_a
            .work_propose(root_input("Round trip transfer", "rt-root"), at(0))
            .unwrap(),
    );
    holder_a
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: String::new(),
            },
            at(1),
        )
        .unwrap();
    holder_a
        .work_note_on(Some(&work.short_ref), "initial contribution", &[], at(2))
        .unwrap();

    // Leave a no-links completion attempt pending on holder A's first claim fence.
    let stale_done = WorkCompleteInput {
        source_id: None,
        landing: None,
        links: Vec::new(),
        link_basis: None,
        capture: None,
        evidence: Vec::new(),
        acceptance: None,
        note: Some("stale attempt from fence 1".into()),
        idempotency_key: "stale-done-fence-1".into(),
    };
    let mut operator = SqliteStore::open(&database).unwrap();
    let basis = holder_a
        .protocol_basis(&operator, true, false, None, at(3))
        .unwrap();
    let claim_a1 = operator.current_work_claim(work.work_id).unwrap().unwrap();
    operator
        .begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
            project_id: &project,
            session_id: &claim_a1.holder,
            operation: "work_complete",
            idempotency_key: "stale-done-fence-1",
            intent: &holder_a.protocol_intent(&stale_done),
            basis: &basis,
            now: at(3),
        })
        .unwrap();

    // Operator transfers A -> B, then B -> A.
    let first_transfer = operator
        .transfer_work_claim(
            &crate::domain::TransferWorkClaimRequest {
                project_id: project.clone(),
                work_id: claim_a1.work_id,
                claim_id: claim_a1.claim_id,
                claim_fence: claim_a1.fence,
                claim_revision: claim_a1.revision,
                successor: Some(SessionId("holder-b".into())),
                by: "operator".into(),
                reason: "first provider pause".into(),
                idempotency_key: "transfer-a-to-b".into(),
            },
            || at(4),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let claim_b = first_transfer.successor.unwrap();
    let _second_transfer = operator
        .transfer_work_claim(
            &crate::domain::TransferWorkClaimRequest {
                project_id: project.clone(),
                work_id: claim_b.work_id,
                claim_id: claim_b.claim_id,
                claim_fence: claim_b.fence,
                claim_revision: claim_b.revision,
                successor: Some(SessionId("holder-a".into())),
                by: "operator".into(),
                reason: "second provider pause".into(),
                idempotency_key: "transfer-b-to-a".into(),
            },
            || at(5),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(operator);

    // Holder A completes under a fresh intent on the new fence.
    let completed = holder_a
        .work_complete_on(
            Some(&work.short_ref),
            WorkCompleteInput {
                source_id: None,
                landing: None,
                links: Vec::new(),
                link_basis: None,
                capture: Some(crate::work_service::WorkCompletionCaptureInput {
                    summary: "fresh completion after return".into(),
                    refs: Vec::new(),
                }),
                evidence: Vec::new(),
                acceptance: None,
                note: None,
                idempotency_key: "fresh-done-fence-5".into(),
            },
            at(6),
        )
        .unwrap();
    assert!(matches!(completed, WorkCompleteResult::Completed(_)));

    // Retrying the stale pending key from fence 1 must be refused with the
    // first transfer's locator rather than returning the later intent's seal.
    let error = holder_a
        .work_complete_on(Some(&work.short_ref), stale_done, at(7))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("operator claim transfer")
            && error.contains("first provider pause")
            && error.contains(first_transfer.release_event.as_str()),
        "{error}"
    );
}

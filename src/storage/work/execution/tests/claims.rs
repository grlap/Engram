use super::*;

#[test]
fn delegated_planning_cannot_revise_a_foreign_live_claim() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-claimed-planning", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let live_claim = claim(&mut store, &root, "holder", "holder-claim", 1, 300);
    let delegated_result = store.decompose_work(
        &DecomposeWorkRequest {
            parent_id: root.work_id,
            expected_parent_revision: root.revision,
            children: vec![
                child("first", ChildRequirement::Required, "First"),
                child("second", ChildRequirement::Required, "Second"),
            ],
            prerequisites: Vec::new(),
            authority: delegated(&root.project_id.0, "planner"),
            actor: actor("planner"),
            idempotency_key: "foreign-delegated-plan".into(),
            created_at: at(2),
        },
        &DevelopmentNoopRedactor,
    );
    assert!(matches!(
        delegated_result,
        Err(StoreError::WorkPeerDecompositionRefused { parent }) if parent == root.work_id
    ));
    assert_eq!(store.get_work_item(root.work_id).unwrap(), root);
    assert_eq!(
        store.current_work_claim(root.work_id).unwrap(),
        Some(live_claim.clone())
    );

    let decomposition = store
        .decompose_work(
            &DecomposeWorkRequest {
                parent_id: root.work_id,
                expected_parent_revision: root.revision,
                children: vec![
                    child("first", ChildRequirement::Required, "First"),
                    child("second", ChildRequirement::Required, "Second"),
                ],
                prerequisites: Vec::new(),
                authority: WorkPlanningAuthority::Claim {
                    run_id: live_claim.run_id,
                    holder: live_claim.holder.clone(),
                    claim_id: live_claim.claim_id,
                    claim_fence: live_claim.fence,
                },
                actor: actor("holder"),
                idempotency_key: "holder-claim-plan".into(),
                created_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("claim holder can plan without stranding its claim");
    let rebased_claim = store
        .current_work_claim(root.work_id)
        .unwrap()
        .expect("claim remains active");
    assert_eq!(rebased_claim.claim_id, live_claim.claim_id);
    assert_eq!(rebased_claim.fence, live_claim.fence);
    assert_eq!(
        rebased_claim.accepted_work_revision,
        decomposition.parent.revision
    );
}

#[test]
fn submillisecond_work_and_claim_times_bind_to_millisecond_projections() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let created_at = at(0) + Duration::nanoseconds(999_999_999);
    let mut request = root_request("project-fractional-time", "root", 0);
    request.created_at = created_at;
    let root = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .expect("create work with submillisecond timestamp");
    assert_eq!(store.get_work_item(root.work_id).unwrap(), root);

    let claimed_at = at(1) + Duration::nanoseconds(999_999_999);
    let claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: root.work_id,
                expected_work_revision: root.revision,
                expected_run_id: Some(root.active_run_id.expect("active run")),
                holder: SessionId("holder".into()),
                ttl_seconds: 30,
                recovery_reason: None,
                actor: actor("holder"),
                idempotency_key: "fractional-claim".into(),
                claimed_at,
            },
            &DevelopmentNoopRedactor,
        )
        .expect("claim with submillisecond timestamp");
    assert_eq!(store.current_work_claim(root.work_id).unwrap(), Some(claim));
}

#[test]
fn claim_expiry_overflow_is_a_typed_refusal() {
    assert!(matches!(
        claim_expiry(DateTime::<Utc>::MAX_UTC, 1),
        Err(StoreError::InvalidWork(_))
    ));
}

#[test]
fn claims_recover_across_connections_and_handoff_fences_old_sessions() {
    let directory = crate::test_support::temp_home().expect("tempdir");
    let database = directory.path().join("work.db");
    let mut first = SqliteStore::open(&database).expect("first connection");
    let root = first
        .create_work(
            &root_request("project-b", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let mut second = SqliteStore::open(&database).expect("second connection");
    let initial = claim(&mut first, &root, "agent-a", "claim-a", 1, 10);
    let conflict = second.claim_work(
        &ClaimWorkRequest {
            work_id: root.work_id,
            expected_work_revision: root.revision,
            expected_run_id: Some(root.active_run_id.expect("active run")),
            holder: SessionId("agent-b".into()),
            ttl_seconds: 10,
            recovery_reason: None,
            actor: actor("agent-b"),
            idempotency_key: "claim-b-too-soon".into(),
            claimed_at: at(2),
        },
        &DevelopmentNoopRedactor,
    );
    assert!(matches!(conflict, Err(StoreError::WorkClaimHeld { .. })));

    let missing_recovery = second.claim_work(
        &ClaimWorkRequest {
            work_id: root.work_id,
            expected_work_revision: root.revision,
            expected_run_id: Some(root.active_run_id.expect("active run")),
            holder: SessionId("agent-b".into()),
            ttl_seconds: 20,
            recovery_reason: None,
            actor: actor("agent-b"),
            idempotency_key: "claim-b-missing-recovery".into(),
            claimed_at: at(12),
        },
        &DevelopmentNoopRedactor,
    );
    assert!(matches!(missing_recovery, Err(StoreError::InvalidWork(_))));
    assert_eq!(
        second.current_work_claim(root.work_id).unwrap(),
        Some(initial.clone())
    );

    let whitespace_recovery = second.claim_work(
        &ClaimWorkRequest {
            work_id: root.work_id,
            expected_work_revision: root.revision,
            expected_run_id: Some(root.active_run_id.expect("active run")),
            holder: SessionId("agent-b".into()),
            ttl_seconds: 20,
            recovery_reason: Some("   ".into()),
            actor: actor("agent-b"),
            idempotency_key: "claim-b-empty-recovery-reason".into(),
            claimed_at: at(12),
        },
        &DevelopmentNoopRedactor,
    );
    assert!(matches!(
        whitespace_recovery,
        Err(StoreError::InvalidWork(_))
    ));
    assert_eq!(
        second.current_work_claim(root.work_id).unwrap(),
        Some(initial.clone())
    );

    let recovered = claim(&mut second, &root, "agent-b", "claim-b", 12, 20);
    assert_eq!(recovered.claim_id, initial.claim_id);
    assert!(recovered.fence > initial.fence);
    let stale = first.checkpoint_work(
        &CheckpointWorkRequest {
            work_id: root.work_id,
            run_id: initial.run_id,
            expected_work_revision: root.revision,
            holder: SessionId("agent-a".into()),
            claim_id: initial.claim_id,
            claim_fence: initial.fence,
            summary: "stale".into(),
            evidence: Some(Vec::new()),
            actor: actor("agent-a"),
            idempotency_key: "stale-checkpoint".into(),
            checkpointed_at: at(13),
        },
        &DevelopmentNoopRedactor,
    );
    assert!(matches!(stale, Err(StoreError::WorkClaimMismatch { .. })));

    let offer = second
        .offer_work_handoff(
            &OfferWorkHandoffRequest {
                work_id: root.work_id,
                run_id: recovered.run_id,
                expected_work_revision: root.revision,
                from: recovered.holder.clone(),
                to: SessionId("agent-c".into()),
                claim_id: recovered.claim_id,
                claim_fence: recovered.fence,
                ttl_seconds: 30,
                checkpoint_summary: "ready for agent-c".into(),
                actor: actor("agent-b"),
                idempotency_key: "offer".into(),
                offered_at: at(14),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("offer handoff");
    second
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("handoff corruption savepoint");
    let mut tampered_offer = offer.clone();
    tampered_offer.to = SessionId("forged-recipient".into());
    second
        .connection
        .execute(
            "UPDATE work_handoff_offers SET offer_json = ?2 WHERE offer_id = ?1",
            params![
                offer.offer_id.0.to_string(),
                serde_json::to_vec(&tampered_offer).expect("tampered offer JSON")
            ],
        )
        .expect("tamper offer projection");
    assert!(matches!(
        second.work_handoff_offers(root.work_id),
        Err(StoreError::InvalidWorkProjection(_))
    ));
    let corrupted = second.verify_all().expect("inspect handoff corruption");
    assert!(
        corrupted
            .invalid_work_records
            .iter()
            .any(|record| record.contains("work_handoff_offer"))
    );
    restore_savepoint(&second);
    let before_refusal = crate::storage::test_database_shape_snapshot(&second.connection).unwrap();
    let blocked_while_pending = second.record_work_evidence(
        &RecordWorkEvidenceRequest {
            work_id: root.work_id,
            run_id: recovered.run_id,
            expected_work_revision: root.revision,
            holder: recovered.holder.clone(),
            claim_id: recovered.claim_id,
            claim_fence: recovered.fence,
            summary: "must not land".into(),
            refs: Vec::new(),
            actor: actor("agent-b"),
            idempotency_key: "pending-write".into(),
            recorded_at: at(15),
        },
        &DevelopmentNoopRedactor,
    );
    let blocked_while_pending = blocked_while_pending.expect_err("a live offer refuses evidence");
    assert!(
        matches!(&blocked_while_pending, StoreError::WorkHandoffPending { offer_id }
        if *offer_id == offer.offer_id)
    );
    assert_eq!(
        crate::store_error_value(&blocked_while_pending)["error"]["code"],
        "work_invalid"
    );
    assert_eq!(
        blocked_while_pending.to_string(),
        StoreError::InvalidWork(crate::storage::PENDING_HANDOFF_REFUSAL.into()).to_string()
    );
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&second.connection).unwrap(),
        before_refusal
    );
    let accepted = first
        .accept_work_handoff(
            &AcceptWorkHandoffRequest {
                work_id: root.work_id,
                offer_id: offer.offer_id,
                to: SessionId("agent-c".into()),
                actor: actor("agent-c"),
                idempotency_key: "accept".into(),
                accepted_at: at(16),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("accept handoff");
    assert_eq!(accepted.holder, SessionId("agent-c".into()));
    assert!(accepted.fence > recovered.fence);
    let replay = first
        .accept_work_handoff(
            &AcceptWorkHandoffRequest {
                work_id: root.work_id,
                offer_id: offer.offer_id,
                to: SessionId("agent-c".into()),
                actor: actor("agent-c"),
                idempotency_key: "accept".into(),
                accepted_at: at(16),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("idempotent accept");
    assert_eq!(replay, accepted);
    let accepted_evidence = evidence(
        &mut first,
        &root,
        &accepted,
        "agent-c",
        "accepted-evidence",
        17,
    );
    let predecessor_checkpoint = complete(
        &mut first,
        &root,
        &accepted,
        "agent-c",
        &accepted_evidence,
        "stale-handoff-complete",
        18,
    );
    assert!(matches!(
        predecessor_checkpoint,
        Err(StoreError::WorkCompletionRefused { .. })
    ));
    checkpoint(
        &mut first,
        &root,
        &accepted,
        "agent-c",
        "accepted-checkpoint",
        19,
        std::slice::from_ref(&accepted_evidence),
    );
    let seal = complete(
        &mut first,
        &root,
        &accepted,
        "agent-c",
        &accepted_evidence,
        "accepted-complete",
        20,
    )
    .expect("complete after current-fence checkpoint");
    let accounting = first
        .completion_root_execution(&first.stored_seal_id(&seal))
        .unwrap();
    assert_eq!(accounting.waivers.len(), 1);
    assert_eq!(accounting.expected_contributors.len(), 3);
    let run = second.get_work_run(accepted.run_id).expect("persisted run");
    assert_eq!(run.executor, Some(SessionId("agent-c".into())));
}

#[test]
fn same_holder_plain_claim_retakes_a_lapsed_claim_and_replays_exactly() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("same-holder-retake", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let initial = claim(&mut store, &root, "holder", "initial-claim", 1, 2);
    checkpoint(
        &mut store,
        &root,
        &initial,
        "holder",
        "activate-before-plain-retake",
        2,
        &[],
    );
    let active = store
        .current_work_claim(root.work_id)
        .expect("claim after checkpoint")
        .expect("active claim");
    let request = ClaimWorkRequest {
        work_id: root.work_id,
        expected_work_revision: root.revision,
        expected_run_id: Some(active.run_id),
        holder: active.holder.clone(),
        ttl_seconds: 60,
        recovery_reason: None,
        actor: actor("holder"),
        idempotency_key: "plain-same-holder-retake".into(),
        claimed_at: active.expires_at,
    };
    let retaken = store
        .claim_work(&request, &DevelopmentNoopRedactor)
        .expect("same holder retakes without recovery ceremony");
    assert_eq!(retaken.claim_id, active.claim_id);
    assert!(retaken.fence > active.fence);
    assert_eq!(
        retaken.expires_at,
        active.expires_at + Duration::seconds(60)
    );
    assert_eq!(
        store
            .get_work_run(retaken.run_id)
            .expect("retaken run")
            .state,
        WorkRunState::Active,
        "ordinary same-holder retake preserves checkpointed run state"
    );
    let events_before_replay =
        canonical_work_events_for_item(&store.connection, root.work_id).expect("claim history");
    assert!(matches!(
        events_before_replay.last().map(|event| &event.transition),
        Some(WorkTransition::Claimed {
            recovered: true,
            ..
        })
    ));

    let replay = store
        .claim_work(&request, &DevelopmentNoopRedactor)
        .expect("exact retake replay");
    assert_eq!(replay, retaken);
    assert_eq!(
        canonical_work_events_for_item(&store.connection, root.work_id)
            .expect("history after replay")
            .len(),
        events_before_replay.len(),
        "exact replay must not append a second retake event"
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[derive(Clone, Copy)]
enum Restriction {
    Blocker,
    Prerequisite,
    Deferral,
}

fn restricted_live_claim(
    restriction: Restriction,
) -> (SqliteStore, WorkItem, WorkClaim, WorkAvailability) {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("restricted-transfer", "work", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &work, "holder", "initial", 1, 300);
    let authority = WorkPlanningAuthority::Claim {
        run_id: held.run_id,
        holder: held.holder.clone(),
        claim_id: held.claim_id,
        claim_fence: held.fence,
    };
    let availability = match restriction {
        Restriction::Blocker => {
            store
                .add_work_blocker(
                    &AddWorkBlockerRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        kind: crate::domain::WorkBlockerKind::Manual,
                        detail: "await decision".into(),
                        authority,
                        actor: actor("holder"),
                        idempotency_key: "block".into(),
                        blocked_at: at(2),
                    },
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
            WorkAvailability::Blocked
        }
        Restriction::Prerequisite => {
            let prerequisite = store
                .create_work(
                    &root_request("restricted-transfer", "prerequisite", 0),
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .add_work_prerequisite(
                    &crate::domain::ChangeWorkPrerequisiteRequest {
                        work_id: work.work_id,
                        prerequisite_id: prerequisite.work_id,
                        expected_revision: work.revision,
                        authority,
                        actor: actor("holder"),
                        idempotency_key: "require".into(),
                        changed_at: at(2),
                    },
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
            WorkAvailability::Blocked
        }
        Restriction::Deferral => {
            store
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: work.revision,
                        patch: WorkRevisionPatch {
                            deferred_until: Some(at(2_000_000)),
                            ..WorkRevisionPatch::default()
                        },
                        authority,
                        actor: actor("holder"),
                        idempotency_key: "defer".into(),
                        updated_at: at(2),
                    },
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
            WorkAvailability::Deferred
        }
    };
    let held = store.current_work_claim(work.work_id).unwrap().unwrap();
    let work = store.get_work_item(work.work_id).unwrap();
    (store, work, held, availability)
}

#[test]
fn operator_claim_transfer_preserves_scheduling_restrictions_on_the_live_run() {
    for restriction in [
        Restriction::Blocker,
        Restriction::Prerequisite,
        Restriction::Deferral,
    ] {
        let (mut store, work, live, availability) = restricted_live_claim(restriction);
        let before = store.inspect_work(work.work_id, at(3)).unwrap();
        assert_eq!(before.availability, availability);
        let request = crate::domain::TransferWorkClaimRequest {
            project_id: work.project_id,
            work_id: work.work_id,
            claim_id: live.claim_id,
            claim_fence: live.fence,
            claim_revision: live.revision,
            successor: Some(SessionId("successor".into())),
            by: "coordinator".into(),
            reason: "holder session stopped".into(),
            idempotency_key: "transfer".into(),
        };
        let transfer = store
            .transfer_work_claim(&request, || at(3), &DevelopmentNoopRedactor)
            .unwrap();
        let successor = transfer.successor.as_ref().unwrap();
        assert_eq!(successor.holder, SessionId("successor".into()));
        assert_eq!(successor.run_id, live.run_id);
        assert!(transfer.release.claim.fence > live.fence);
        assert!(successor.fence > transfer.release.claim.fence);
        assert_eq!(
            store.current_work_claim(work.work_id).unwrap().as_ref(),
            Some(successor)
        );
        assert_eq!(store.inspect_work(work.work_id, at(3)).unwrap(), before);
        assert_eq!(
            store
                .transfer_work_claim(&request, || at(4), &DevelopmentNoopRedactor)
                .unwrap(),
            transfer
        );
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

#[test]
fn same_holder_plain_retake_refuses_blocked_and_deferred_work() {
    for restriction in [Restriction::Blocker, Restriction::Deferral] {
        let (mut store, work, live, availability) = restricted_live_claim(restriction);
        let refused = store.claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: work.revision,
                expected_run_id: Some(live.run_id),
                holder: live.holder,
                ttl_seconds: 60,
                recovery_reason: None,
                actor: actor("holder"),
                idempotency_key: "plain-retake".into(),
                claimed_at: live.expires_at,
            },
            &DevelopmentNoopRedactor,
        );
        assert!(
            matches!(refused, Err(StoreError::InvalidWork(reason)) if reason.contains(&format!("{availability:?}")))
        );
    }
}

#[test]
fn same_holder_plain_retake_replays_across_connections() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("engram.sqlite3");
    let mut first = SqliteStore::open(&database).expect("first connection");
    let root = first
        .create_work(
            &root_request("retake-contention", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let initial = claim(&mut first, &root, "holder", "initial", 1, 1);
    let request = ClaimWorkRequest {
        work_id: root.work_id,
        expected_work_revision: root.revision,
        expected_run_id: Some(initial.run_id),
        holder: initial.holder.clone(),
        ttl_seconds: 60,
        recovery_reason: None,
        actor: actor("holder"),
        idempotency_key: "retake-contention-key".into(),
        claimed_at: at(3),
    };
    let mut second = SqliteStore::open(&database).expect("second connection");
    let retaken = first
        .claim_work(&request, &DevelopmentNoopRedactor)
        .expect("first connection retakes");
    assert!(retaken.fence > initial.fence);
    let replay = second
        .claim_work(&request, &DevelopmentNoopRedactor)
        .expect("second connection replays the retake");
    assert_eq!(replay, retaken);
    assert_eq!(
        canonical_work_events_for_item(&first.connection, root.work_id)
            .expect("claim history")
            .into_iter()
            .filter(|event| matches!(
                event.transition,
                WorkTransition::Claimed {
                    recovered: true,
                    ..
                }
            ))
            .count(),
        1
    );
}

#[test]
fn holder_mutations_renew_refusals_do_not_and_plain_claim_retakes() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-renewal", "renewal-root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let initial = claim(&mut store, &root, "holder", "renewal-claim", 1, 10);
    assert_eq!(initial.expires_at, at(11));

    evidence(&mut store, &root, &initial, "holder", "renewal-evidence", 2);
    let after_evidence = store
        .current_work_claim(root.work_id)
        .expect("claim after evidence")
        .expect("live claim");
    assert_eq!(
        after_evidence.expires_at,
        at(2) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert_eq!(after_evidence.revision, initial.revision + 1);

    checkpoint(
        &mut store,
        &root,
        &after_evidence,
        "holder",
        "renewal-checkpoint",
        3,
        &[],
    );
    let after_checkpoint = store
        .current_work_claim(root.work_id)
        .expect("claim after checkpoint")
        .expect("live claim");
    assert_eq!(
        after_checkpoint.expires_at,
        at(3) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert_eq!(after_checkpoint.revision, after_evidence.revision + 1);

    let revised = store
        .revise_work(
            &ReviseWorkRequest {
                work_id: root.work_id,
                expected_revision: root.revision,
                patch: WorkRevisionPatch {
                    priority: Some(2),
                    ..WorkRevisionPatch::default()
                },
                authority: WorkPlanningAuthority::Claim {
                    run_id: after_checkpoint.run_id,
                    holder: after_checkpoint.holder.clone(),
                    claim_id: after_checkpoint.claim_id,
                    claim_fence: after_checkpoint.fence,
                },
                actor: actor("holder"),
                idempotency_key: "renewal-revise".into(),
                updated_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("claim-bound revision");
    let after_revision = store
        .current_work_claim(root.work_id)
        .expect("claim after revision")
        .expect("live claim");
    assert_eq!(
        after_revision.expires_at,
        at(4) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert_eq!(after_revision.revision, after_checkpoint.revision + 1);
    assert_eq!(after_revision.accepted_work_revision, revised.revision);

    let offer = store
        .offer_work_handoff(
            &OfferWorkHandoffRequest {
                work_id: revised.work_id,
                run_id: after_revision.run_id,
                expected_work_revision: revised.revision,
                from: after_revision.holder.clone(),
                to: SessionId("next-holder".into()),
                claim_id: after_revision.claim_id,
                claim_fence: after_revision.fence,
                ttl_seconds: 30,
                checkpoint_summary: "handoff renewal checkpoint".into(),
                actor: actor("holder"),
                idempotency_key: "renewal-offer".into(),
                offered_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("handoff offer");
    let after_offer = store
        .current_work_claim(root.work_id)
        .expect("claim after offer")
        .expect("live claim");
    assert_eq!(
        after_offer.expires_at,
        at(5) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert_eq!(after_offer.revision, after_revision.revision + 1);
    assert_eq!(offer.expires_at, at(35));

    store
        .cancel_work_handoff(
            &CancelWorkHandoffRequest {
                work_id: revised.work_id,
                run_id: after_offer.run_id,
                expected_work_revision: revised.revision,
                holder: after_offer.holder.clone(),
                offer_id: offer.offer_id,
                claim_id: after_offer.claim_id,
                claim_fence: after_offer.fence,
                reason: "continue with the current holder".into(),
                actor: actor("holder"),
                idempotency_key: "renewal-cancel".into(),
                cancelled_at: at(6),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("cancel handoff");
    let after_cancel = store
        .current_work_claim(root.work_id)
        .expect("claim after cancellation")
        .expect("live claim");
    assert_eq!(
        after_cancel.expires_at,
        at(6) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert_eq!(after_cancel.revision, after_offer.revision + 1);

    let refused_at = at(7);
    assert!(matches!(
        store.checkpoint_work(
            &CheckpointWorkRequest {
                work_id: revised.work_id,
                run_id: after_cancel.run_id,
                expected_work_revision: revised.revision - 1,
                holder: after_cancel.holder.clone(),
                claim_id: after_cancel.claim_id,
                claim_fence: after_cancel.fence,
                summary: "stale revision must not renew".into(),
                evidence: Some(Vec::new()),
                actor: actor("holder"),
                idempotency_key: "refused-renewal".into(),
                checkpointed_at: refused_at,
            },
            &DevelopmentNoopRedactor,
        ),
        Err(StoreError::WorkRevisionConflict { .. })
    ));
    assert_eq!(
        store
            .current_work_claim(root.work_id)
            .expect("claim after refused checkpoint")
            .expect("live claim"),
        after_cancel,
        "a refused holder mutation must not renew the claim"
    );

    let retake_root = store
        .create_work(
            &root_request("project-renewal", "retake-renewal-root", 10),
            &DevelopmentNoopRedactor,
        )
        .expect("second root");
    let lapsed = claim(
        &mut store,
        &retake_root,
        "holder",
        "lapsed-renewal-claim",
        11,
        2,
    );
    checkpoint(
        &mut store,
        &retake_root,
        &lapsed,
        "holder",
        "activate-before-lapse",
        12,
        &[],
    );
    let active = store
        .current_work_claim(retake_root.work_id)
        .expect("claim after activating checkpoint")
        .expect("active claim");
    let retaken_at = active.expires_at;
    let retaken_claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: retake_root.work_id,
                expected_work_revision: retake_root.revision,
                expected_run_id: Some(active.run_id),
                holder: active.holder.clone(),
                ttl_seconds: DEFAULT_WORK_CLAIM_TTL_SECONDS,
                recovery_reason: None,
                actor: ActorContext {
                    source_tool: Some("work_update".into()),
                    reason: "claim ambient local work".into(),
                    ..actor("holder")
                },
                idempotency_key: "plain-retake-before-checkpoint".into(),
                claimed_at: retaken_at,
            },
            &DevelopmentNoopRedactor,
        )
        .expect("holder plain retake");
    assert!(retaken_claim.fence > active.fence);
    assert_eq!(
        store
            .get_work_run(retaken_claim.run_id)
            .expect("run after retake")
            .state,
        WorkRunState::Active,
        "plain retake preserves checkpointed run state"
    );
    let retake_event = canonical_work_events_for_item(&store.connection, retake_root.work_id)
        .expect("retake history")
        .pop()
        .expect("retake event");
    assert_eq!(
        retake_event.actor.source_tool.as_deref(),
        Some("work_update")
    );
    assert_eq!(retake_event.actor.reason, "claim ambient local work");
    store
        .checkpoint_work(
            &CheckpointWorkRequest {
                work_id: retake_root.work_id,
                run_id: retaken_claim.run_id,
                expected_work_revision: retake_root.revision,
                holder: retaken_claim.holder.clone(),
                claim_id: retaken_claim.claim_id,
                claim_fence: retaken_claim.fence,
                summary: "resume after plain retake".into(),
                evidence: Some(Vec::new()),
                actor: actor("holder"),
                idempotency_key: "retaken-renewal".into(),
                checkpointed_at: retaken_at,
            },
            &DevelopmentNoopRedactor,
        )
        .expect("checkpoint revalidates the preflight fence");
    let after_retake_checkpoint = store
        .current_work_claim(retake_root.work_id)
        .expect("claim after retake")
        .expect("active retaken claim");
    assert_eq!(after_retake_checkpoint.fence, retaken_claim.fence);
    assert_eq!(
        after_retake_checkpoint.expires_at,
        retaken_at + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn shared_work_capture_requires_the_exact_live_holder_and_renews_once() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-work-note-claim".into());
    let root = store
        .create_work(
            &root_request(&project.0, "work-note-root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let initial = claim(&mut store, &root, "holder", "work-note-claim", 1, 10);
    let holder = SessionId("holder".into());
    let peer = SessionId("peer".into());
    store
        .focus_work_session(&project, &holder, root.work_id, at(1))
        .expect("holder focus");
    store
        .focus_work_session(&project, &peer, root.work_id, at(1))
        .expect("peer focus");

    let request = NoteRequest {
        project_id: project.clone(),
        task_id: None,
        work_id: Some(root.work_id),
        prose: "Evidence: the exact claim holder captured shared work memory".into(),
        visibility: NoteVisibility::Shared,
        kind: None,
        authority: None,
        sensitivity: None,
        title: None,
        tags: Vec::new(),
        evidence: Vec::new(),
        refs: vec!["test:work-note-holder".into()],
        actor: actor("holder"),
        idempotency_key: "work-note-holder".into(),
        created_at: at(2),
    };
    let receipt = store
        .insert_historical_memory_fixture(&request, &DevelopmentNoopRedactor)
        .expect("live holder capture");
    assert_eq!(receipt.work_positions.len(), 9);
    let renewed = store
        .current_work_claim(root.work_id)
        .expect("claim after capture")
        .expect("live claim");
    assert_eq!(renewed.revision, initial.revision + 1);
    assert_eq!(
        renewed.expires_at,
        at(2) + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    let latest = canonical_work_events_for_item(&store.connection, root.work_id)
        .expect("canonical work history")
        .pop()
        .expect("memory capture event");
    assert_eq!(latest.claim.as_ref(), Some(&renewed));
    assert!(matches!(
        latest.transition,
        WorkTransition::MemoryCaptured { version, assertion }
            if version == receipt.version && assertion == receipt.assertion
    ));

    let replay = store
        .insert_historical_memory_fixture(&request, &DevelopmentNoopRedactor)
        .expect("exact replay");
    assert!(replay.duplicate);
    assert_eq!(
        store
            .current_work_claim(root.work_id)
            .expect("claim after replay")
            .expect("live claim"),
        renewed
    );

    let mut foreign = request.clone();
    foreign.actor = actor("peer");
    foreign.idempotency_key = "work-note-peer".into();
    foreign.created_at = at(3);
    assert!(matches!(
        store.insert_historical_memory_fixture(&foreign, &DevelopmentNoopRedactor),
        Err(StoreError::WorkClaimMismatch { work }) if work == root.work_id
    ));
    assert_eq!(
        store
            .current_work_claim(root.work_id)
            .expect("claim after foreign refusal")
            .expect("live claim"),
        renewed
    );

    let mut lapsed = request;
    lapsed.idempotency_key = "work-note-lapsed".into();
    lapsed.created_at = renewed.expires_at;
    assert!(matches!(
        store.insert_historical_memory_fixture(&lapsed, &DevelopmentNoopRedactor),
        Err(StoreError::WorkClaimLapsed { work, .. }) if work == root.work_id
    ));
    let retaken_claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: root.work_id,
                expected_work_revision: root.revision,
                expected_run_id: Some(renewed.run_id),
                holder: renewed.holder.clone(),
                ttl_seconds: DEFAULT_WORK_CLAIM_TTL_SECONDS,
                recovery_reason: None,
                actor: ActorContext {
                    source_tool: Some("work_update".into()),
                    reason: "claim ambient local work".into(),
                    ..actor("holder")
                },
                idempotency_key: "plain-retake-before-note".into(),
                claimed_at: lapsed.created_at,
            },
            &DevelopmentNoopRedactor,
        )
        .expect("own lapsed claim retake");
    let lapsed_receipt = store
        .insert_historical_memory_fixture(&lapsed, &DevelopmentNoopRedactor)
        .expect("note capture uses the retaken claim");
    let retaken = store
        .current_work_claim(root.work_id)
        .expect("claim after note capture")
        .expect("retaken claim");
    assert_eq!(retaken.fence, retaken_claim.fence);
    assert!(retaken.fence > renewed.fence);
    assert_eq!(
        retaken.expires_at,
        lapsed.created_at + Duration::seconds(DEFAULT_WORK_CLAIM_TTL_SECONDS)
    );
    let events_before_replay =
        canonical_work_events_for_item(&store.connection, root.work_id).expect("work history");
    assert!(matches!(
        events_before_replay
            .iter()
            .rev()
            .nth(1)
            .map(|event| &event.transition),
        Some(WorkTransition::Claimed {
            recovered: true,
            ..
        })
    ));
    let replay = store
        .insert_historical_memory_fixture(&lapsed, &DevelopmentNoopRedactor)
        .expect("exact post-retake note replay");
    assert!(replay.duplicate);
    assert_eq!(replay.version, lapsed_receipt.version);
    assert_eq!(
        canonical_work_events_for_item(&store.connection, root.work_id)
            .expect("history after replay")
            .len(),
        events_before_replay.len()
    );
    assert_eq!(
        store
            .current_work_claim(root.work_id)
            .expect("claim after replay")
            .expect("retaken claim"),
        retaken
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn release_requires_nonempty_waiver_reason_and_persists_audit_reasons() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-release-reason", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let claim = claim(&mut store, &root, "holder", "claim", 1, 100);
    let request = ReleaseWorkRequest {
        work_id: root.work_id,
        run_id: claim.run_id,
        expected_work_revision: root.revision,
        holder: claim.holder.clone(),
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
        reason: "  planned pause  ".into(),
        waiver_reason: Some("   ".into()),
        actor: actor("holder"),
        idempotency_key: "release-empty-waiver-reason".into(),
        released_at: at(2),
    };
    assert!(matches!(
        store.release_work(&request, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidWork(_))
    ));
    assert_eq!(
        store.current_work_claim(root.work_id).unwrap(),
        Some(claim.clone())
    );

    let released = store
        .release_work(
            &ReleaseWorkRequest {
                waiver_reason: Some("  holder left before contributing  ".into()),
                idempotency_key: "release-with-audit-reasons".into(),
                ..request
            },
            &DevelopmentNoopRedactor,
        )
        .expect("release with attributed waiver");
    assert_eq!(released.claim.state, WorkClaimState::Released);
    assert_eq!(released.waiver_recorded, Some(true));
    let entry = store
        .work_event_tail(root.work_id, 1)
        .expect("release event")
        .pop()
        .expect("release tail");
    let event: WorkEvent =
        load_typed_work_object(&store.connection, &entry.object_id, "work_event")
            .expect("canonical release event");
    assert!(matches!(
        event.transition,
        WorkTransition::Released { reason, .. } if reason == "planned pause"
    ));
    assert_eq!(
        crate::storage::work::root_state::resolve(
            &store.connection,
            event.root_execution.as_ref().expect("release head")
        )
        .expect("release root execution")
        .waivers[0]
            .reason,
        "holder left before contributing"
    );
    let next_holder = SessionId("next-holder".into());
    assert!(
        !store
            .work_claim_recovery_required(root.work_id, &next_holder)
            .expect("waived holder is already accounted")
    );
    let successor = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: root.work_id,
                expected_work_revision: root.revision,
                expected_run_id: Some(root.active_run_id.expect("active run")),
                holder: next_holder,
                ttl_seconds: 60,
                recovery_reason: None,
                actor: actor("next-holder"),
                idempotency_key: "ordinary-claim-after-waiver".into(),
                claimed_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("an accounted prior holder needs no second recovery waiver");
    assert_eq!(successor.holder, SessionId("next-holder".into()));
    assert!(store.verify_all().expect("integrity").is_healthy());
}

/// The root execution recorded by the newest event on `work`.
fn latest_root_execution(store: &SqliteStore, work: WorkId) -> crate::domain::RootExecution {
    let entry = store
        .work_event_tail(work, 1)
        .expect("event tail")
        .pop()
        .expect("latest event");
    let event: WorkEvent =
        load_typed_work_object(&store.connection, &entry.object_id, "work_event")
            .expect("canonical event");
    crate::storage::work::root_state::resolve(
        &store.connection,
        event.root_execution.as_ref().expect("root head"),
    )
    .expect("root execution")
}

/// Whether `holder` has a contribution or a waiver in the newest root
/// execution recorded on `work`.
fn holder_accounted(store: &SqliteStore, work: WorkId, holder: &SessionId) -> bool {
    let execution = latest_root_execution(store, work);
    execution
        .contributions
        .iter()
        .any(|contribution| &contribution.participant == holder)
        || execution
            .waivers
            .iter()
            .any(|waiver| &waiver.participant == holder)
}

#[test]
fn release_without_contribution_or_reason_is_a_typed_refusal_that_changes_nothing() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-release-waiver-required", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let claim = claim(&mut store, &root, "holder", "claim", 1, 100);
    let last_event = |store: &SqliteStore| {
        store
            .work_event_tail(root.work_id, 1)
            .expect("event tail")
            .pop()
            .expect("latest event")
            .object_id
    };
    let event_before = last_event(&store);
    assert!(!holder_accounted(&store, root.work_id, &claim.holder));
    let request = ReleaseWorkRequest {
        work_id: root.work_id,
        run_id: claim.run_id,
        expected_work_revision: root.revision,
        holder: claim.holder.clone(),
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
        reason: "planned pause".into(),
        waiver_reason: None,
        actor: actor("holder"),
        idempotency_key: "release-without-waiver".into(),
        released_at: at(2),
    };
    assert!(matches!(
        store.release_work(&request, &DevelopmentNoopRedactor),
        Err(StoreError::WorkReleaseWaiverRequired { work }) if work == root.work_id
    ));
    // The claim, the root and the event history are all as they were.
    assert_eq!(
        store.current_work_claim(root.work_id).unwrap(),
        Some(claim.clone())
    );
    assert_eq!(last_event(&store), event_before);
    assert!(!holder_accounted(&store, root.work_id, &claim.holder));

    let released = store
        .release_work(
            &ReleaseWorkRequest {
                waiver_reason: Some("  redirected before any work  ".into()),
                idempotency_key: "release-with-waiver".into(),
                ..request
            },
            &DevelopmentNoopRedactor,
        )
        .expect("release with an attributed waiver");
    assert_eq!(released.claim.state, WorkClaimState::Released);
    assert_eq!(released.waiver_recorded, Some(true));
    assert!(holder_accounted(&store, root.work_id, &claim.holder));
    let execution = latest_root_execution(&store, root.work_id);
    assert_eq!(execution.waivers.len(), 1);
    assert_eq!(execution.waivers[0].participant, claim.holder);
    assert_eq!(execution.waivers[0].waived_by, "holder");
    assert_eq!(execution.waivers[0].reason, "redirected before any work");
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn a_waived_holder_may_claim_again_and_contribute() {
    // The waiver was true when written and records are immutable, so a later
    // contribution by the same session stands beside it.
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-waiver-then-contribution", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let first = claim(&mut store, &root, "holder", "claim", 1, 100);
    store
        .release_work(
            &ReleaseWorkRequest {
                work_id: root.work_id,
                run_id: first.run_id,
                expected_work_revision: root.revision,
                holder: first.holder.clone(),
                claim_id: first.claim_id,
                claim_fence: first.fence,
                reason: "redirected".into(),
                waiver_reason: Some("redirected before any work".into()),
                actor: actor("holder"),
                idempotency_key: "release-with-waiver".into(),
                released_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("release with waiver");
    let root = store.get_work_item(root.work_id).unwrap();
    let again = claim(&mut store, &root, "holder", "claim-again", 3, 100);
    checkpoint(&mut store, &root, &again, "holder", "contribute", 4, &[]);
    let execution = latest_root_execution(&store, root.work_id);
    assert!(
        execution
            .waivers
            .iter()
            .any(|waiver| waiver.participant == first.holder)
    );
    assert!(
        execution
            .contributions
            .iter()
            .any(|contribution| contribution.participant == first.holder)
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn a_release_waives_only_the_releasing_participant_of_a_shared_root() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-shared-root-waiver", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let root_claim = claim(&mut store, &root, "root-holder", "root-claim", 1, 300);
    checkpoint(
        &mut store,
        &root,
        &root_claim,
        "root-holder",
        "root-checkpoint",
        2,
        &[],
    );
    let root = store.get_work_item(root.work_id).unwrap();
    let live = store
        .current_work_claim(root.work_id)
        .unwrap()
        .expect("root claim");
    let decomposition = store
        .decompose_work(
            &DecomposeWorkRequest {
                parent_id: root.work_id,
                expected_parent_revision: root.revision,
                children: vec![child("first", ChildRequirement::Required, "First")],
                prerequisites: Vec::new(),
                authority: WorkPlanningAuthority::Claim {
                    run_id: live.run_id,
                    holder: live.holder.clone(),
                    claim_id: live.claim_id,
                    claim_fence: live.fence,
                },
                actor: actor("root-holder"),
                idempotency_key: "root-plan".into(),
                created_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("decompose");
    let first = decomposition.children[0].clone();
    let child_claim = claim(&mut store, &first, "child-holder", "child-claim", 4, 300);
    store
        .release_work(
            &ReleaseWorkRequest {
                work_id: first.work_id,
                run_id: child_claim.run_id,
                expected_work_revision: first.revision,
                holder: child_claim.holder.clone(),
                claim_id: child_claim.claim_id,
                claim_fence: child_claim.fence,
                reason: "handed back".into(),
                waiver_reason: Some("handed back before any work".into()),
                actor: actor("child-holder"),
                idempotency_key: "child-release".into(),
                released_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("child release with waiver");
    let execution = latest_root_execution(&store, first.work_id);
    let child_holder = SessionId("child-holder".into());
    let root_holder = SessionId("root-holder".into());
    assert_eq!(execution.waivers.len(), 1);
    assert_eq!(execution.waivers[0].participant, child_holder);
    assert!(
        execution
            .contributions
            .iter()
            .any(|contribution| contribution.participant == root_holder)
    );
    assert!(
        execution
            .contributions
            .iter()
            .all(|contribution| contribution.participant != child_holder)
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn a_release_stores_whether_it_recorded_the_waiver_and_replays_it() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-release-waiver-flag", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let holder = SessionId("holder".into());
    let first = claim(&mut store, &root, "holder", "claim", 1, 100);
    let release =
        |claim: &WorkClaim, waiver: Option<&str>, key: &str, second: i64| ReleaseWorkRequest {
            work_id: root.work_id,
            run_id: claim.run_id,
            expected_work_revision: root.revision,
            holder: claim.holder.clone(),
            claim_id: claim.claim_id,
            claim_fence: claim.fence,
            reason: "released".into(),
            waiver_reason: waiver.map(str::to_owned),
            actor: actor(claim.holder.0.as_str()),
            idempotency_key: key.into(),
            released_at: at(second),
        };

    // The first release writes the waiver and says so; replaying its key
    // returns the stored decision and appends nothing.
    let waived = release(&first, Some("redirected before any work"), "waive", 2);
    let released = store
        .release_work(&waived, &DevelopmentNoopRedactor)
        .expect("release with a waiver");
    assert_eq!(released.waiver_recorded, Some(true));
    let events = store.work_event_tail(root.work_id, 1).expect("tail");
    let replayed = store
        .release_work(&waived, &DevelopmentNoopRedactor)
        .expect("replay");
    assert_eq!(replayed, released);
    assert_eq!(
        store.work_event_tail(root.work_id, 1).expect("tail"),
        events
    );

    // Waived, the same session may claim again and release without a reason:
    // it is accounted, so no new waiver is written.
    let again = claim(&mut store, &root, "holder", "claim-again", 3, 100);
    let released = store
        .release_work(
            &release(&again, None, "release-again", 4),
            &DevelopmentNoopRedactor,
        )
        .expect("an accounted holder releases without a reason");
    assert_eq!(released.waiver_recorded, Some(false));
    let execution = latest_root_execution(&store, root.work_id);
    assert_eq!(execution.waivers.len(), 1);
    assert!(holder_accounted(&store, root.work_id, &holder));

    // A holder that contributed is not waived even when it gives a reason.
    let other = claim(&mut store, &root, "other", "claim-other", 5, 100);
    checkpoint(&mut store, &root, &other, "other", "contribute", 6, &[]);
    let root = store.get_work_item(root.work_id).unwrap();
    let released = store
        .release_work(
            &ReleaseWorkRequest {
                expected_work_revision: root.revision,
                ..release(&other, Some("pausing"), "release-other", 7)
            },
            &DevelopmentNoopRedactor,
        )
        .expect("release after a contribution");
    assert_eq!(released.waiver_recorded, Some(false));
    let execution = latest_root_execution(&store, root.work_id);
    assert!(
        execution
            .waivers
            .iter()
            .all(|waiver| waiver.participant == holder)
    );
    assert!(store.verify_all().expect("integrity").is_healthy());
}

#[test]
fn a_stored_release_result_without_the_flag_reads_as_no_recorded_decision() {
    let claim = WorkClaim {
        claim_id: WorkClaimId(uuid::Uuid::nil()),
        work_id: WorkId(uuid::Uuid::nil()),
        run_id: WorkRunId(uuid::Uuid::nil()),
        accepted_work_revision: 1,
        holder: SessionId("holder".into()),
        expires_at: at(1),
        revision: 2,
        fence: 2,
        state: WorkClaimState::Released,
    };
    let stored = serde_json::to_value(&claim).expect("claim json");
    let read: WorkRelease = serde_json::from_value(stored).expect("read as stored");
    assert_eq!(read.claim, claim);
    assert_eq!(read.waiver_recorded, None);
    let written = serde_json::to_value(WorkRelease {
        claim,
        waiver_recorded: Some(false),
    })
    .expect("release json");
    assert_eq!(written["waiver_recorded"], serde_json::json!(false));
    assert_eq!(written["state"], serde_json::json!("released"));
}

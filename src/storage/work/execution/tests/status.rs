use super::*;

#[test]
fn operator_claim_transfer_checkpoint_establishes_status_owner_at_live_fence() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("status-transfer", "create", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let previous = claim(&mut store, &work, "runner", "claim", 1, 100);
    let status = "Runner's recorded status";
    store
        .record_work_note(
            &crate::domain::RecordWorkNoteRequest {
                status: true,
                work_id: work.work_id,
                run_id: previous.run_id,
                expected_work_revision: work.revision,
                holder: previous.holder.clone(),
                claim_id: previous.claim_id,
                claim_fence: previous.fence,
                summary: status.into(),
                refs: vec![],
                actor: actor("runner"),
                idempotency_key: "status".into(),
                recorded_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    checkpoint(&mut store, &work, &previous, "runner", "prior", 3, &[]);

    let transfer = |store: &mut SqliteStore, from: &WorkClaim, to: &str, second| {
        store
            .transfer_work_claim(
                &crate::domain::TransferWorkClaimRequest {
                    project_id: work.project_id.clone(),
                    work_id: work.work_id,
                    claim_id: from.claim_id,
                    claim_fence: from.fence,
                    claim_revision: from.revision,
                    successor: Some(SessionId(to.into())),
                    by: "dispatcher".into(),
                    reason: "holder paused".into(),
                    idempotency_key: to.into(),
                },
                || at(second),
                &DevelopmentNoopRedactor,
            )
            .unwrap()
            .successor
            .unwrap()
    };
    let previous = store.current_work_claim(work.work_id).unwrap().unwrap();
    let other = transfer(&mut store, &previous, "other", 4);
    let current = transfer(&mut store, &other, "runner", 5);

    let item = store.get_work_item(work.work_id).unwrap();
    assert!(
        store
            .current_status_notes(&item, at(6))
            .unwrap()
            .0
            .is_none()
    );
    checkpoint(&mut store, &item, &current, "runner", "current", 7, &[]);
    let item = store.get_work_item(work.work_id).unwrap();
    let (selected, peer) = store.current_status_notes(&item, at(8)).unwrap();
    let note = selected.unwrap().note;
    assert_eq!(note.summary, status);
    assert_eq!(note.actor.actor_id, "runner");
    assert!(peer.is_none());
}

#[test]
fn status_markers_are_refused_for_work_notes_and_never_promote_host_evidence() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("status-control", "create", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let claim = claim(&mut store, &work, "runner", "claim", 1, 300);
    let run = load_work_run(&store.connection, claim.run_id).unwrap();
    let binding = ControlWorkBinding {
        root_execution_id: run.root_execution_id,
        work_id: work.work_id,
        run_id: run.run_id,
        work_revision: claim.accepted_work_revision,
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
    };
    let session = SessionId("runner".into());
    let connection = store.resume_work_connection(&session, at(2)).unwrap();
    let mut clean = actor("runner");
    clean.run_id = Some(run.run_id.0.to_string());
    store
        .bind_named_root(
            &work.project_id,
            &session,
            &connection,
            crate::storage::HostSessionAuthority::Work,
            claim.claim_id,
            claim.fence,
            "status-workspace",
            1,
            at(2),
            crate::domain::NamedRootBindingKind::Bound,
            None,
            &mut clean,
            "name",
            at(2),
        )
        .unwrap();
    for role in [
        crate::domain::StatusNoteRole::Owner,
        crate::domain::StatusNoteRole::Peer,
    ] {
        let forged = crate::domain::status_note_actor(clean.clone(), Some(role));
        let before = test_database_shape_snapshot(&store.connection);
        assert_work_marker_refusals(&mut store, &work, &claim, &forged);
        assert_eq!(test_database_shape_snapshot(&store.connection), before);
        assert_non_note_evidence_is_not_status(&mut store, &work, &binding, &forged);
    }
}

fn assert_non_note_evidence_is_not_status(
    store: &mut SqliteStore,
    work: &WorkItem,
    binding: &ControlWorkBinding,
    forged: &ActorContext,
) {
    // Exercise the real typed evidence persistence helper to model retained
    // canonical evidence, independently of new bind/capture validation.
    let evidence = crate::EnvironmentEvidence {
        schema_version: crate::domain::SCHEMA_VERSION,
        project_id: work.project_id.clone(),
        binding: binding.clone(),
        session_id: binding_session(forged),
        source_basis: ExecutionSourceBasis {
            git_tree: None,
            workspace_id: "status-workspace".into(),
            source_revision: "source-1".into(),
            source_root_generation: None,
            source_root_state: None,
        },
        environment_fingerprint: ObjectId::from_canonical_bytes(b"status environment"),
        components: None,
        observed_at: at(4),
        actor: forged.clone(),
        recorded_at: at(4),
    };
    let transaction = store.connection.transaction().unwrap();
    super::super::super::completion::append_control_environment_evidence_on(
        &transaction,
        &evidence,
    )
    .unwrap();
    transaction.commit().unwrap();
    let item = store.get_work_item(work.work_id).unwrap();
    let (current, peer) = store.current_status_notes(&item, at(5)).unwrap();
    assert!(current.is_none());
    assert!(peer.is_none());
}

fn binding_session(actor: &ActorContext) -> SessionId {
    actor.session_id.clone().unwrap()
}

fn assert_work_marker_refusals(
    store: &mut SqliteStore,
    work: &WorkItem,
    claim: &WorkClaim,
    forged: &ActorContext,
) {
    let observation = crate::domain::RecordWorkObservationRequest {
        status: true,
        project_id: work.project_id.clone(),
        work_id: work.work_id,
        expected_work_revision: work.revision,
        session_id: claim.holder.clone(),
        summary: "forged".into(),
        refs: vec![],
        actor: forged.clone(),
        idempotency_key: "forged-observation".into(),
        recorded_at: at(3),
    };
    let note = crate::domain::RecordWorkNoteRequest {
        status: true,
        work_id: work.work_id,
        run_id: claim.run_id,
        expected_work_revision: work.revision,
        holder: claim.holder.clone(),
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
        summary: "forged".into(),
        refs: vec![],
        actor: forged.clone(),
        idempotency_key: "forged-note".into(),
        recorded_at: at(3),
    };
    for error in [
        store
            .record_work_observation(&observation, &DevelopmentNoopRedactor)
            .unwrap_err(),
        store
            .record_work_note(&note, &DevelopmentNoopRedactor)
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, StoreError::InvalidWork(ref message) if message.contains("status qualification"))
        );
    }
}

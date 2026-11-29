use super::*;
use crate::storage::work::test_support::{checkpoint, complete, evidence};
use crate::task_sync::{
    TaskSyncExportOptions,
    activity::{ActivityMap, ActivityNotice, ActivityState},
};

mod retention;
mod validation;
mod without_alias;

fn export(store: &SqliteStore, project: &ProjectId, machine: &str) -> TaskTree {
    store
        .export_task_tree_with_options(
            project,
            &TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some(machine.into()),
            },
        )
        .unwrap()
        .tree
}

fn notices(tree: &TaskTree) -> Vec<&ActivityNotice> {
    tree.tasks
        .iter()
        .flat_map(|task| task.activity.values())
        .flat_map(|map| map.values())
        .collect()
}

fn round_trip(tree: &TaskTree) {
    let bytes = tree.documents().unwrap();
    let parsed = TaskTree::from_documents(&bytes).unwrap();
    let mut target = SqliteStore::open_in_memory().unwrap();
    import(&mut target, &parsed);
    let before = state(&target);
    assert!(
        !target
            .import_task_tree(
                &tree.project.project_id,
                &actor("importer"),
                &parsed,
                false,
                at(6)
            )
            .unwrap()
            .changed
    );
    assert_eq!(
        target
            .export_task_tree(&tree.project.project_id)
            .unwrap()
            .documents()
            .unwrap(),
        bytes
    );
    assert!(target.verify_all().unwrap().is_healthy());
    assert_eq!(state(&target), before);
    for table in [
        "work_runs",
        "work_claims",
        "work_handoff_offers",
        "work_completion_seals",
        "work_feed_entries",
    ] {
        let count: i64 = target
            .connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "activity imported no authority into {table}");
    }
    for item in &tree.tasks {
        let restored = target.get_work_item(item.id).unwrap();
        assert!(restored.restored && restored.active_run_id.is_none());
    }
}

fn release(store: &mut SqliteStore, work: &WorkItem, live: &crate::WorkClaim, second: i64) {
    store
        .release_work(
            &crate::domain::ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: live.run_id,
                expected_work_revision: work.revision,
                holder: live.holder.clone(),
                claim_id: live.claim_id,
                claim_fence: live.fence,
                reason: "private execution reason".into(),
                waiver_reason: Some("participant left".into()),
                actor: actor(&live.holder.0),
                idempotency_key: format!("release-{second}"),
                released_at: at(second),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
}

#[test]
fn task_sync_activity_start_renew_release_recover_preserve_original_identity() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("activity", "create", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let live = claim(&mut store, &work, "first", "claim", 1, 10);
    let work = store.get_work_item(work.work_id).unwrap();
    let started = export(&store, &work.project_id, "machine-A");
    assert!(!started.project.notes_included);
    assert_eq!(notices(&started).len(), 1);
    let notice = notices(&started)[0].clone();
    assert_eq!(notice.state, ActivityState::Started);
    assert_eq!(notice.state_revision, 1);
    assert_eq!(notice.event_id, notice.activity_id);
    assert_eq!(notice.actor.actor_id, "first");
    let event =
        query::canonical_work_event_records_for_item(&store.connection, work.work_id).unwrap();
    assert!(event.iter().any(|(id, event)| id == &notice.activity_id
        && matches!(event.transition, crate::WorkTransition::Claimed { .. })));
    round_trip(&started);
    let renewed = claim(&mut store, &work, "first", "renew", 2, 20);
    checkpoint(&mut store, &work, &renewed, "first", "checkpoint", 3, &[]);
    assert_eq!(
        export(&store, &work.project_id, "machine-A")
            .documents()
            .unwrap(),
        started.documents().unwrap()
    );
    // Recovery advances the fence but records no end to its expired predecessor.
    let records =
        query::canonical_work_event_records_for_item(&store.connection, work.work_id).unwrap();
    let recovered_at =
        records.last().unwrap().1.claim.as_ref().unwrap().expires_at + chrono::Duration::seconds(1);
    let recovered = store
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: work.revision,
                expected_run_id: work.active_run_id,
                holder: crate::SessionId("second".into()),
                ttl_seconds: 100,
                recovery_reason: Some("recover expired work".into()),
                actor: actor("second"),
                idempotency_key: "recover".into(),
                claimed_at: recovered_at,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let recovered_tree = export(&store, &work.project_id, "machine-A");
    assert_eq!(notices(&recovered_tree).len(), 2);
    assert!(
        notices(&recovered_tree)
            .iter()
            .all(|n| n.state == ActivityState::Started && n.state_revision == 1)
    );
    round_trip(&recovered_tree);
    let released_second = (recovered_at - at(0)).num_seconds() + 1;
    release(&mut store, &work, &recovered, released_second);
    let released = export(&store, &work.project_id, "machine-A");
    let first = notices(&released)
        .into_iter()
        .find(|n| n.actor.actor_id == "first")
        .unwrap();
    assert_eq!(first, &notice);
    let second = notices(&released)
        .into_iter()
        .find(|n| n.actor.actor_id == "second")
        .unwrap();
    assert_eq!(second.state, ActivityState::Released);
    assert_eq!(second.state_revision, 2);
    assert_ne!(second.event_id, second.activity_id);
    round_trip(&released);
    let text = String::from_utf8(serde_json::to_vec(&released.tasks[0].activity).unwrap()).unwrap();
    for excluded in [
        live.claim_id.0.to_string(),
        live.run_id.0.to_string(),
        "private execution reason".into(),
        "claim_fence".into(),
        "expires_at".into(),
        "session_id".into(),
    ] {
        assert!(
            !text.contains(&excluded),
            "exported private field {excluded}"
        );
    }
}

#[test]
fn operator_claim_transfer_publishes_only_successor_authored_activity() {
    enum FirstAction {
        Renew,
        Checkpoint,
        Note,
        Verification,
    }
    for first_action in [
        FirstAction::Renew,
        FirstAction::Checkpoint,
        FirstAction::Note,
        FirstAction::Verification,
    ] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let work = store
            .create_work(
                &root_request("operator-activity", "create", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let first = claim(&mut store, &work, "former", "first", 1, 100);
        let work = store.get_work_item(work.work_id).unwrap();
        let request = crate::domain::TransferWorkClaimRequest {
            project_id: work.project_id.clone(),
            work_id: work.work_id,
            claim_id: first.claim_id,
            claim_fence: first.fence,
            claim_revision: first.revision,
            successor: Some(crate::SessionId("worker".into())),
            by: "dispatcher".into(),
            reason: "holder paused".into(),
            idempotency_key: "transfer".into(),
        };
        let transferred = store
            .transfer_work_claim(&request, || at(2), &crate::DevelopmentNoopRedactor)
            .unwrap();
        assert_eq!(
            store
                .transfer_work_claim(
                    &request,
                    || panic!("clock on committed replay"),
                    &crate::DevelopmentNoopRedactor
                )
                .unwrap(),
            transferred
        );
        let before = export(&store, &work.project_id, "machine-A");
        assert_eq!(notices(&before).len(), 1);
        assert_eq!(notices(&before)[0].state, ActivityState::Released);
        let successor = transferred.successor.unwrap();
        let snapshot = store
            .save_work_graph_snapshot(
                &work.project_id,
                &actor("reader"),
                None,
                crate::WorkGraphSnapshotDestinationKind::Stdout,
                at(2),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        assert!(snapshot.document.body.records.iter().any(|record| {
            matches!(&record.payload, crate::graph_snapshot::WorkGraphSnapshotRecordPayload::Native { history }
                if history.events.iter().any(|event| event.kind == "claimed"
                    && event.actor.actor_id == "dispatcher"
                    && event.reason.as_deref() == Some("operator transferred live claim")))
        }));
        match first_action {
            FirstAction::Renew => {
                claim(&mut store, &work, "worker", "renew", 3, 100);
            }
            FirstAction::Checkpoint => {
                checkpoint(
                    &mut store,
                    &work,
                    &successor,
                    "worker",
                    "checkpoint",
                    3,
                    &[],
                );
            }
            FirstAction::Note => {
                evidence(&mut store, &work, &successor, "worker", "proof", 3);
            }
            FirstAction::Verification => {
                crate::storage::work::test_support::host_verification(
                    &mut store,
                    &work,
                    &successor,
                    "worker",
                    "verify",
                    crate::domain::VerificationKind::Test,
                    crate::domain::VerificationResult::Passed,
                    3,
                );
            }
        }
        let active = export(&store, &work.project_id, "machine-A");
        assert_eq!(notices(&active).len(), 2);
        let notice = notices(&active)
            .into_iter()
            .find(|n| n.state == ActivityState::Started)
            .unwrap();
        assert_eq!(notice.actor.actor_id, "worker");
        release(&mut store, &work, &successor, 4);
        let ended = export(&store, &work.project_id, "machine-A");
        let last = &ended.tasks[0].activity["machine-A"][&notice.activity_id];
        assert_eq!(last.actor, notice.actor);
        assert_eq!(last.state, ActivityState::Released);
    }
}

fn reopen_work_with_prior_activity(store: &mut SqliteStore, project: &ProjectId) -> WorkItem {
    let work = store
        .create_work(
            &root_request(&project.0, "create", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let previous = claim(store, &work, "previous", "previous", 1, 100);
    let proof = store
        .record_work_evidence(
            &crate::domain::RecordWorkEvidenceRequest {
                work_id: work.work_id,
                run_id: previous.run_id,
                expected_work_revision: work.revision,
                holder: previous.holder.clone(),
                claim_id: previous.claim_id,
                claim_fence: previous.fence,
                summary: "focused validation passed".into(),
                refs: Vec::new(),
                actor: actor("previous"),
                idempotency_key: "proof".into(),
                recorded_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    checkpoint(
        store,
        &work,
        &previous,
        "previous",
        "ready",
        3,
        std::slice::from_ref(&proof),
    );
    complete(store, &work, &previous, "previous", &proof, "done", 4).unwrap();
    let ended = store.get_work_item(work.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: work.work_id,
                expected_work_revision: ended.revision,
                reason: "Another iteration".into(),
                actor: actor("planner"),
                idempotency_key: "reopen".into(),
                reopened_at: at(5),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    store.get_work_item(work.work_id).unwrap()
}

#[test]
fn operator_claim_transfer_project_witness_seeks_each_successive_endpoint() {
    let baseline = measure_project_witness(0);
    let noisy = measure_project_witness(32);
    eprintln!("witness VM steps by endpoint: baseline={baseline:?}, noisy={noisy:?}");
    for (baseline, noisy) in baseline.into_iter().zip(noisy) {
        assert!(
            noisy <= baseline + 16,
            "witness endpoint visited unrelated or later rows: baseline={baseline}, noisy={noisy}"
        );
    }
}

fn measure_project_witness(noise: usize) -> [usize; 4] {
    use super::super::evidence::{
        WITNESS_EVENT_DECODES, WitnessedStarts,
        test_support::{capture_feeds_roundtrip, project_store},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let home = crate::test_support::temp_home().unwrap();
    let project = ProjectId("bounded-witness".into());
    let mut store = project_store(home.path(), &project);
    let work = reopen_work_with_prior_activity(&mut store, &project);
    claim(&mut store, &work, "holder", "holder", 6, 100);
    let unrelated = store
        .create_work(
            &root_request(&project.0, "unrelated", 7),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    claim(
        &mut store,
        &unrelated,
        "unrelated",
        "unrelated-claim",
        8,
        100,
    );

    let transfer = |store: &mut SqliteStore, to: &str, second| {
        let from = store.current_work_claim(work.work_id).unwrap().unwrap();
        store
            .transfer_work_claim(
                &crate::domain::TransferWorkClaimRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    claim_id: from.claim_id,
                    claim_fence: from.fence,
                    claim_revision: from.revision,
                    successor: Some(crate::SessionId(to.into())),
                    by: "dispatcher".into(),
                    reason: "holder paused".into(),
                    idempotency_key: to.into(),
                },
                || at(second),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .successor
            .unwrap()
    };
    let first = transfer(&mut store, "first", 9);
    checkpoint(&mut store, &work, &first, "first", "first-action", 10, &[]);
    claim(&mut store, &work, "first", "non-start-action", 11, 100);
    for i in 0..noise {
        let key = format!("unrelated-{i}");
        let unrelated = store
            .create_work(
                &root_request(&project.0, &key, 11),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        claim(&mut store, &unrelated, &key, &key, 11, 100);
    }
    let second = transfer(&mut store, "second", 12);
    checkpoint(
        &mut store,
        &work,
        &second,
        "second",
        "second-action",
        13,
        &[],
    );
    claim(&mut store, &work, "second", "later-event", 14, 100);
    for i in 0..noise {
        claim(
            &mut store,
            &work,
            "second",
            &format!("later-event-{i}"),
            14,
            100,
        );
    }

    let events =
        query::canonical_work_event_records_for_item(&store.connection, work.work_id).unwrap();
    let actions = events
        .iter()
        .filter(|(_, event)| {
            event.run_id == Some(first.run_id)
                && (event.actor.actor_id == "first" || event.actor.actor_id == "second")
                && super::super::activity::successor_action(&event.transition)
        })
        .collect::<Vec<_>>();
    let [
        (first_id, first_action),
        (non_start_id, non_start_action),
        (second_id, second_action),
        _,
        ..,
    ] = actions.as_slice()
    else {
        panic!("expected two starts, each followed by another worker action");
    };
    let prefix_len = |id: &ObjectId| {
        let end = events
            .iter()
            .position(|(event_id, _)| event_id == id)
            .unwrap();
        events[..=end]
            .iter()
            .filter(|(_, event)| event.run_id == Some(first.run_id))
            .count()
    };
    let packs = capture_feeds_roundtrip(
        &mut store,
        &project,
        vec![crate::FeedId::Project(project.clone())],
        vec![first_id.clone(), second_id.clone()],
    );
    let admissions = packs.iter().map(|_| ObjectId::mint()).collect::<Vec<_>>();
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    receiver
        .retain_evidence_batch(&project, &packs.iter().zip(&admissions).collect::<Vec<_>>())
        .unwrap();

    WITNESS_EVENT_DECODES.with(|count| count.set(0));
    let mut witness = WitnessedStarts::default();
    // Count the production endpoint probes, range scans and canonical lookups.
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    receiver
        .connection
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let mut corroborates = |id, event, expected| {
        assert_eq!(
            witness.contains(&receiver.connection, id, event).unwrap(),
            expected
        );
        steps.swap(0, Ordering::Relaxed)
    };
    let first_steps = corroborates(first_id, first_action, true);
    assert_eq!(
        WITNESS_EVENT_DECODES.with(std::cell::Cell::get),
        prefix_len(first_id)
    );
    let second_steps = corroborates(second_id, second_action, true);
    let non_start_steps = corroborates(non_start_id, non_start_action, false);
    let cached_steps = corroborates(first_id, first_action, true);
    assert_eq!(
        WITNESS_EVENT_DECODES.with(std::cell::Cell::get),
        prefix_len(second_id)
    );
    receiver
        .connection
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    [first_steps, second_steps, non_start_steps, cached_steps]
}

#[test]
fn operator_claim_transfer_release_preserves_the_observed_renewal_fence() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("claims.sqlite3");
    let mut owner = SqliteStore::open(&database).unwrap();
    let mut operator = SqliteStore::open(&database).unwrap();
    let work = owner
        .create_work(
            &root_request("claim-renewal", "create", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let observed = claim(&mut owner, &work, "holder", "claim", 1, 100);
    let request = crate::domain::TransferWorkClaimRequest {
        project_id: work.project_id.clone(),
        work_id: work.work_id,
        claim_id: observed.claim_id,
        claim_fence: observed.fence,
        claim_revision: observed.revision,
        successor: None,
        by: "operator".into(),
        reason: "holder paused".into(),
        idempotency_key: "release".into(),
    };
    let expired = operator
        .transfer_work_claim(
            &request,
            || observed.expires_at,
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(expired.to_string().contains("basis changed"));
    assert_eq!(
        owner.current_work_claim(work.work_id).unwrap().as_ref(),
        Some(&observed)
    );
    let released = operator
        .transfer_work_claim(&request, || at(2), &crate::DevelopmentNoopRedactor)
        .unwrap();
    let renewal = crate::domain::ClaimWorkRequest {
        work_id: work.work_id,
        expected_work_revision: work.revision,
        expected_run_id: Some(observed.run_id),
        holder: observed.holder.clone(),
        ttl_seconds: 100,
        recovery_reason: None,
        actor: actor("holder"),
        idempotency_key: String::new(),
        claimed_at: at(3),
    };
    let error = owner
        .claim_work_with_basis(&renewal, Some(&observed), &crate::DevelopmentNoopRedactor)
        .unwrap_err();
    assert!(error.to_string().contains(released.release_event.as_str()));
    let next_basis = owner.current_work_claim(work.work_id).unwrap().unwrap();
    assert_eq!(next_basis.state, crate::WorkClaimState::Released);
    let fresh = owner
        .claim_work_with_basis(&renewal, Some(&next_basis), &crate::DevelopmentNoopRedactor)
        .unwrap();
    assert!(fresh.fence > next_basis.fence);
    release(&mut owner, &work, &fresh, 4);
    assert!(
        owner
            .claim_transfer_refusal(work.work_id, fresh.run_id, &fresh.holder, None)
            .unwrap()
            .is_none()
    );
    let retained = owner
        .claim_transfer_refusal(
            work.work_id,
            observed.run_id,
            &observed.holder,
            Some(observed.fence),
        )
        .unwrap()
        .unwrap();
    assert!(
        retained
            .to_string()
            .contains(released.release_event.as_str())
    );
}

#[test]
fn task_sync_activity_handoff_finishes_successor_without_rewriting_first_actor() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("handoff-activity", "create", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let live = claim(&mut store, &work, "outgoing", "claim", 1, 100);
    let work = store.get_work_item(work.work_id).unwrap();
    let started = export(&store, &work.project_id, "machine-A");
    let first_id = notices(&started)[0].activity_id.clone();
    let offer = store
        .offer_work_handoff(
            &crate::domain::OfferWorkHandoffRequest {
                work_id: work.work_id,
                run_id: live.run_id,
                expected_work_revision: work.revision,
                from: live.holder.clone(),
                to: crate::SessionId("incoming".into()),
                claim_id: live.claim_id,
                claim_fence: live.fence,
                ttl_seconds: 100,
                checkpoint_summary: "private handoff".into(),
                actor: actor("outgoing"),
                idempotency_key: "offer".into(),
                offered_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    assert_eq!(
        export(&store, &work.project_id, "machine-A")
            .documents()
            .unwrap(),
        started.documents().unwrap()
    );
    let successor = store
        .accept_work_handoff(
            &crate::domain::AcceptWorkHandoffRequest {
                work_id: work.work_id,
                offer_id: offer.offer_id,
                to: crate::SessionId("incoming".into()),
                actor: actor("incoming"),
                idempotency_key: "accept".into(),
                accepted_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let transferred = export(&store, &work.project_id, "machine-A");
    let old = &transferred.tasks[0].activity["machine-A"][&first_id];
    assert_eq!(old.state, ActivityState::Released);
    assert_eq!(old.actor.actor_id, "outgoing");
    let next = notices(&transferred)
        .into_iter()
        .find(|n| n.actor.actor_id == "incoming")
        .unwrap();
    assert_eq!(next.state, ActivityState::Started);
    assert_eq!(old.event_id, next.activity_id);
    round_trip(&transferred);
    let proof = evidence(&mut store, &work, &successor, "incoming", "evidence", 4);
    checkpoint(
        &mut store,
        &work,
        &successor,
        "incoming",
        "checkpoint",
        5,
        std::slice::from_ref(&proof),
    );
    complete(
        &mut store, &work, &successor, "incoming", &proof, "complete", 6,
    )
    .unwrap();
    let finished = export(&store, &work.project_id, "machine-A");
    assert_eq!(finished.tasks[0].activity["machine-A"][&first_id], *old);
    let last = notices(&finished)
        .into_iter()
        .find(|n| n.actor.actor_id == "incoming")
        .unwrap();
    assert_eq!(last.state, ActivityState::Finished);
    assert_eq!(last.state_revision, 2);
    round_trip(&finished);
}

#[test]
fn task_sync_activity_disposal_abandons_only_current_recorded_episode() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let work = store
        .create_work(
            &root_request("disposal-activity", "create", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    claim(&mut store, &work, "worker", "claim", 1, 100);
    let work = store.get_work_item(work.work_id).unwrap();
    store
        .dispose_work(
            &crate::domain::DisposeWorkRequest {
                work_id: work.work_id,
                expected_work_revision: work.revision,
                disposition: crate::WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "cancelled by planner".into(),
                actor: actor("worker"),
                idempotency_key: "dispose".into(),
                disposed_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let tree = export(&store, &work.project_id, "machine-A");
    assert_eq!(notices(&tree)[0].state, ActivityState::Abandoned);
    assert_eq!(notices(&tree)[0].actor.actor_id, "worker");
    round_trip(&tree);
}

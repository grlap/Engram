//! Historical canonical fixtures; these do not admit a merged graph or claim
//! that a Git commit or remote push actually ran.

use super::*;
use crate::task_sync::ledger::{
    OutgoingFailure, OutgoingReconciliation, PublicationObservation, RetainedCommit,
};
use rusqlite::params;

mod budget;

struct History {
    basis: ConfirmedExportBasis,
    recipe: ObjectId,
    start: ObjectId,
    local: RetainedCommit,
    unknown: ObjectId,
}

fn comparison(label: &str) -> ObjectId {
    CanonicalObject::freeze(&label).unwrap().key().clone()
}

fn commit(operation: uuid::Uuid, label: &str) -> RetainedCommit {
    RetainedCommit {
        oid: comparison(label).to_string(),
        tree: comparison(&format!("tree {label}")).to_string(),
        parents: Vec::new(),
        retention_ref: format!("refs/engram/task-sync/exchange/{operation}/commit"),
        raw_bytes_fingerprint: comparison(&format!("raw {label}")),
    }
}

fn history(f: &mut ExportFixture, pushed: bool) -> History {
    let prepared = f.event(Transition::DeltaPrepared {
        intent: Box::new(f.intent.clone()),
        payload: Box::new(f.payload.clone()),
    });
    let local = commit(f.intent.operation, "original local output");
    f.event(Transition::DeltaLocalCommitRecorded {
        prepared: prepared.clone(),
        commit: local.clone(),
    });
    let tip = comparison("concurrent fetched data").to_string();
    let failure = if pushed {
        let push_started = f.event(Transition::PushStarted {
            prepared: prepared.clone(),
        });
        f.event(Transition::PushRejected {
            prepared: prepared.clone(),
            push_started: push_started.clone(),
        });
        OutgoingFailure::NonFastForward {
            push_started,
            fetched_tip: tip.clone(),
        }
    } else {
        OutgoingFailure::AncestryChanged {
            fetched_tip: tip.clone(),
        }
    };
    let mut task = f
        .payload
        .documents
        .values()
        .find_map(Option::as_ref)
        .unwrap()
        .clone();
    task.id = crate::WorkId::new();
    task.title = "Concurrent remote planning".into();
    task.outcome = "Historical planning body.".repeat(8192);
    task.notes.clear();
    let act_id = comparison("concurrent remote activity");
    task.activity = BTreeMap::from([(
        "peer-box".into(),
        BTreeMap::from([(
            act_id.clone(),
            crate::task_sync::activity::ActivityNotice {
                activity_id: act_id.clone(),
                task_id: task.id,
                origin_machine: "peer-box".into(),
                actor: crate::task_sync::SharedActor {
                    actor_id: "peer/remote".into(),
                    actor_kind: "agent".into(),
                },
                state: crate::task_sync::activity::ActivityState::Started,
                state_revision: 1,
                event_id: act_id,
            },
        )]),
    )]);
    let mut resolved = f.intent.clone();
    resolved.operation = uuid::Uuid::new_v4();
    resolved.key = resolved.operation.to_string();
    resolved.expected_head = Some(local.oid.clone());
    resolved.candidate.operation = resolved.operation;
    resolved.candidate.directory = retention::delta::candidate_directory(
        &f.binding.repository.git_directory,
        resolved.operation,
    );
    resolved.candidate.changed = BTreeSet::from([task.id]);
    resolved.candidate.output.inventory_root = f
        .intent
        .candidate
        .output
        .inventory_root
        .including(&task)
        .unwrap();
    let DeltaBasis::Outgoing { export_before, .. } = &mut resolved.basis else {
        unreachable!()
    };
    export_before.anchor = PreparedExportAnchor::Prepared {
        event: prepared.clone(),
    };
    export_before.cut = f.intent.local_cut.clone();
    export_before.membership = f.intent.candidate.output.clone();
    let payload = DeltaCandidatePayload {
        format: DELTA_PAYLOAD_FORMAT.into(),
        project_id: f.binding.project.clone(),
        operation: resolved.operation,
        output: resolved.candidate.output.clone(),
        documents: BTreeMap::from([(task.id, Some(task))]),
    };
    resolved.candidate.content_fingerprint =
        CanonicalObject::freeze(&payload).unwrap().key().clone();
    let mut selected = commit(resolved.operation, "resolved Git output");
    selected.parents = vec![local.oid.clone(), tip];
    let recipe = f.event(Transition::OutgoingReconciled {
        prepared: prepared.clone(),
        reconciliation: Box::new(OutgoingReconciliation::DeltaResolved {
            failure,
            resolved: Box::new(resolved.clone()),
            payload: Box::new(payload),
            commit: Box::new(selected.clone()),
        }),
    });
    let start = f.event(Transition::OutgoingReconciled {
        prepared: prepared.clone(),
        reconciliation: Box::new(OutgoingReconciliation::PushStarted {
            reconciliation: recipe.clone(),
        }),
    });
    let unknown = f.event(Transition::PushObserved {
        prepared: prepared.clone(),
        observation: PublicationObservation::Unknown { observed_tip: None },
    });
    let outcome = f.event(Transition::PushObserved {
        prepared: prepared.clone(),
        observation: PublicationObservation::Confirmed {
            observed_tip: selected.oid.clone(),
        },
    });
    History {
        basis: ConfirmedExportBasis {
            prepared,
            outcome,
            snapshot: MembershipSnapshot {
                commit: selected,
                membership: resolved.candidate.output,
            },
        },
        recipe,
        start,
        local,
        unknown,
    }
}

fn next(f: &ExportFixture, basis: &ConfirmedExportBasis) -> (DeltaIntent, DeltaCandidatePayload) {
    let (mut intent, payload) = f.next_intent(basis);
    let DeltaBasis::Outgoing { export_before, .. } = &mut intent.basis else {
        unreachable!()
    };
    // The native export basis is the original preparation, not merged Git text.
    export_before.membership = f.intent.candidate.output.clone();
    (intent, payload)
}

#[test]
fn outgoing_resolved_confirmation_selects_merged_membership_without_recapturing_it_as_native() {
    for pushed in [false, true] {
        let mut f = ExportFixture::new(32);
        let h = history(&mut f, pushed);
        let (intent, payload) = next(&f, &h.basis);
        assert_ne!(h.basis.snapshot.membership, f.intent.candidate.output);
        let before = state(&f.store);
        assert_eq!(
            f.store
                .inspect_task_sync_delta_export(&f.id, &intent)
                .unwrap(),
            payload
        );
        assert_eq!(state(&f.store), before);
        assert!(!f.intent.candidate.directory.exists());
        let sql = crate::storage::work::task_sync::closure::membership::head::resolution_sql();
        let metadata: String = f
            .store
            .connection
            .query_row(&sql, [h.recipe.as_str()], |row| row.get(0))
            .unwrap();
        assert!(metadata.len() < 8192);
        let value: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert!(value.get("payload").is_none());
        assert!(value.get("documents").is_none());
        let plan = f
            .store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([h.recipe.as_str()], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("objects_task_sync_membership_checkpoint"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN"), "{plan}");
        let record_bytes: i64 = f
            .store
            .connection
            .query_row(
                "SELECT length(canonical_json) FROM objects WHERE object_id=?1",
                [h.recipe.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(record_bytes > 128 * 1024);
        assert!(metadata.len() < usize::try_from(record_bytes).unwrap() / 16);
    }
}

#[test]
fn outgoing_resolved_confirmation_survives_a_newer_preparation_and_projection_rebuild() {
    let mut f = ExportFixture::new(1);
    let h = history(&mut f, true);
    let (intent, payload) = next(&f, &h.basis);
    f.intent = intent;
    f.payload = payload;
    let prepared = f.event(Transition::DeltaPrepared {
        intent: Box::new(f.intent.clone()),
        payload: Box::new(f.payload.clone()),
    });
    assert!(f.store.verify_all().unwrap().is_healthy());
    drop(f.store);
    SqliteStore::repair_rebuildable_projections(&f.binding.store.database).unwrap();
    let store = SqliteStore::open(&f.binding.store.database).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
    let selected = crate::storage::work::task_sync::ledger::view::read::operation_on(
        &store.connection,
        &f.id,
        &f.binding,
        &prepared,
        &mut crate::storage::work::task_sync::ledger::view::read::ReadBudget::default(),
    )
    .unwrap();
    assert_eq!(selected.prepared, prepared);
    assert!(matches!(selected.intent,
        crate::storage::work::task_sync::ledger::view::read::CheckedRequest::Delta(intent)
        if intent.as_ref() == &f.intent));
}

#[test]
fn outgoing_resolved_confirmation_refuses_original_membership_commit_and_unknown_outcome() {
    let mut f = ExportFixture::new(2);
    let h = history(&mut f, true);
    let before = state(&f.store);
    for scenario in [
        "native_membership",
        "original_commit",
        "unknown",
        "prepared",
        "commit_bytes",
    ] {
        let mut basis = h.basis.clone();
        match scenario {
            "native_membership" => basis.snapshot.membership = f.intent.candidate.output.clone(),
            "original_commit" => basis.snapshot.commit = h.local.clone(),
            "unknown" => basis.outcome.clone_from(&h.unknown),
            "prepared" => basis.prepared = ObjectId::mint(),
            "commit_bytes" => {
                basis.snapshot.commit.raw_bytes_fingerprint =
                    comparison("different retained bytes");
            }
            _ => unreachable!(),
        }
        let (intent, _) = next(&f, &basis);
        assert!(
            f.store
                .inspect_task_sync_delta_export(&f.id, &intent)
                .is_err(),
            "{scenario}"
        );
        assert_eq!(state(&f.store), before);
    }
}

#[test]
fn outgoing_resolved_confirmation_refuses_missing_links_and_forked_canonical_recipes() {
    for scenario in [
        "recipe",
        "start",
        "fork",
        "recipe_parent",
        "retry_recipe",
        "retry_actor",
    ] {
        let mut f = ExportFixture::new(1);
        let h = history(&mut f, true);
        if scenario == "fork" {
            let event: crate::task_sync::ledger::Event =
                crate::storage::work::task_sync::ledger::view::read::object(
                    &f.store.connection,
                    &h.recipe,
                    crate::task_sync::ledger::EVENT_KIND,
                    &mut crate::storage::work::task_sync::ledger::view::read::ReadBudget::default(),
                )
                .unwrap();
            let object = CanonicalObject::mint(&event).unwrap();
            f.store.connection.execute("INSERT INTO objects(object_id,object_kind,canonical_json,created_at) VALUES(?1,?2,?3,'fixture')",
                params![object.key().as_str(), crate::task_sync::ledger::EVENT_KIND, object.bytes()]).unwrap();
        } else if matches!(scenario, "recipe_parent" | "retry_recipe" | "retry_actor") {
            let (id, path) = match scenario {
                "recipe_parent" => (&h.recipe, "$.predecessor"),
                "retry_recipe" => (&h.start, "$.transition.reconciliation.reconciliation"),
                "retry_actor" => (&h.start, "$.actor.reason"),
                _ => unreachable!(),
            };
            f.store.connection.execute(
                "UPDATE objects SET canonical_json=CAST(json_set(canonical_json,?2,?3) AS BLOB) WHERE object_id=?1",
                params![id.as_str(), path, ObjectId::mint().as_str()],
            ).unwrap();
        } else {
            let id = if scenario == "recipe" {
                &h.recipe
            } else {
                &h.start
            };
            f.store
                .connection
                .execute("DELETE FROM objects WHERE object_id=?1", [id.as_str()])
                .unwrap();
        }
        let before = state(&f.store);
        let (intent, _) = next(&f, &h.basis);
        assert!(
            f.store
                .inspect_task_sync_delta_export(&f.id, &intent)
                .is_err(),
            "{scenario}"
        );
        assert_eq!(state(&f.store), before);
    }
}

#[test]
fn confirmed_publication_projection_matches_between_live_append_verify_and_repair_after_delta_resolved()
 {
    let mut f = ExportFixture::new(2);
    let h = history(&mut f, true);
    let (intent, payload) = next(&f, &h.basis);

    // Confirm a second delta anchored to the original preparation that leaves
    // the DeltaResolved task untouched.
    let prepared2 = f.event(Transition::DeltaPrepared {
        intent: Box::new(intent.clone()),
        payload: Box::new(payload),
    });
    let commit2 = commit(intent.operation, "second confirmed delta");
    f.event(Transition::DeltaLocalCommitRecorded {
        prepared: prepared2.clone(),
        commit: commit2.clone(),
    });
    f.event(Transition::PushStarted {
        prepared: prepared2.clone(),
    });
    f.event(Transition::PushObserved {
        prepared: prepared2,
        observation: PublicationObservation::Confirmed {
            observed_tip: commit2.oid,
        },
    });

    // Live incremental projection must stay sparse (only tasks with notes or
    // activity are materialized; plain tasks have zero rows) and agree with verify_all().
    let live_rows: Vec<(String, String, Vec<u8>)> = f
        .store
        .connection
        .prepare(
            "SELECT binding_id, work_id, witness_json
             FROM work_task_sync_confirmed_task_publications
             ORDER BY binding_id, work_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        live_rows.len(),
        1,
        "sparse confirmed-publication projection must materialize only tasks with shared notes or activity, not plain bootstrap/delta members: {live_rows:?}"
    );
    let witness: crate::storage::work::task_sync::ledger::PublishedDisclosureWitness =
        serde_json::from_slice(&live_rows[0].2).unwrap();
    assert!(witness.notes.is_empty());
    assert_eq!(witness.activity["peer-box"].len(), 1);
    assert!(f.store.verify_all().unwrap().is_healthy());

    // Repair must rebuild the exact same confirmed publication rows.
    let db = f.binding.store.database.clone();
    drop(f.store);
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
    let repaired_rows: Vec<(String, String, Vec<u8>)> = reopened
        .connection
        .prepare(
            "SELECT binding_id, work_id, witness_json
             FROM work_task_sync_confirmed_task_publications
             ORDER BY binding_id, work_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(live_rows, repaired_rows);
}

#[test]
fn confirmed_outgoing_publication_reuses_admitted_activity_without_local_replay() {
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource, TaskSyncFolderApply,
        work::task_sync::{
            activity::ACTIVITY_EVENT_VISITS,
            folder_import::{FolderDeltaApply, FolderDeltaBasis, PendingSelections},
        },
    };

    let mut f = ExportFixture::with_alias(1, Some("box-a"));
    let work_id = *f.payload.documents.keys().next().unwrap();

    // Run 4 local shareable claim/release cycles on the native task.
    let worker = crate::storage::work::test_support::actor("worker/a");
    for cycle in 0..4usize {
        let item = f.store.get_work_item(work_id).unwrap();
        let held = f
            .store
            .claim_work(
                &crate::domain::ClaimWorkRequest {
                    work_id,
                    expected_run_id: item.active_run_id,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId("worker/a".into()),
                    ttl_seconds: 3600,
                    actor: worker.clone(),
                    idempotency_key: format!("pub-reuse-claim-{cycle}"),
                    claimed_at: at(40 + cycle as i64 * 2),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let after = f.store.get_work_item(work_id).unwrap();
        f.store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: after.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: format!("released {cycle}"),
                    waiver_reason: Some("no work started".into()),
                    actor: worker.clone(),
                    idempotency_key: format!("pub-reuse-rel-{cycle}"),
                    released_at: at(41 + cycle as i64 * 2),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
    }

    // Export the task with all 4 activity episodes and confirm the outgoing publication
    // in `work_task_sync_confirmed_task_publications`.
    let exported = f
        .store
        .export_task_tree_with_options(&f.binding.project, &f.binding.profile.options())
        .unwrap();
    let doc_with_activity = exported
        .tree
        .tasks
        .iter()
        .find(|t| t.id == work_id)
        .unwrap()
        .clone();
    assert_eq!(doc_with_activity.activity["box-a"].len(), 4);

    f.payload
        .documents
        .insert(work_id, Some(doc_with_activity.clone()));
    let base_root = match &f.intent.basis {
        DeltaBasis::Outgoing { export_before, .. } => export_before.membership.inventory_root,
        _ => panic!("expected outgoing basis"),
    };
    f.payload.output.inventory_root = f
        .payload
        .documents
        .values()
        .flatten()
        .try_fold(base_root, InventoryRoot::including)
        .unwrap();
    f.intent.candidate.output = f.payload.output.clone();
    f.intent.candidate.content_fingerprint =
        CanonicalObject::freeze(&f.payload).unwrap().key().clone();
    let new_cut = producing_origin::cut_on(&f.store.connection, &f.binding.project).unwrap();
    f.intent.local_cut.position.position = new_cut.position;
    f.intent.local_cut.anchor = new_cut.anchor;
    let prepared = f.event(Transition::DeltaPrepared {
        intent: Box::new(f.intent.clone()),
        payload: Box::new(f.payload.clone()),
    });
    let confirmed_commit = commit(f.intent.operation, "confirmed activity publication");
    f.event(Transition::DeltaLocalCommitRecorded {
        prepared: prepared.clone(),
        commit: confirmed_commit.clone(),
    });
    f.event(Transition::PushStarted {
        prepared: prepared.clone(),
    });
    f.event(Transition::PushObserved {
        prepared,
        observation: PublicationObservation::Confirmed {
            observed_tip: confirmed_commit.oid,
        },
    });

    // Verify `work_task_sync_confirmed_task_publications` holds the sparse 4-episode witness.
    let pub_bytes: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT witness_json
             FROM work_task_sync_confirmed_task_publications
             WHERE binding_id = ?1 AND work_id = ?2",
            params![f.id.as_str(), work_id.0.to_string()],
            |row| row.get(0),
        )
        .expect("expected confirmed outgoing publication witness row");
    let pub_witness: crate::storage::work::task_sync::ledger::PublishedDisclosureWitness =
        serde_json::from_slice(&pub_bytes).unwrap();
    assert_eq!(pub_witness.activity["box-a"].len(), 4);

    // Admit the baseline so `retained.activity["box-a"]` identically matches the confirmed publication,
    // and record a clean committed `FolderHead` at the post-baseline cut.
    let basis = f
        .store
        .export_task_sync_folder(&f.binding.project, &f.binding.profile)
        .unwrap()
        .export_basis;
    f.store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &f.binding.project,
                actor: &f.binding.actor,
                tree: &exported.tree,
                export_basis: &basis,
                profile: &f.binding.profile,
                complete: true,
                now: at(60),
            },
            "pub-reuse-baseline",
        )
        .unwrap();
    let head = FolderHead {
        project_id: f.binding.project.clone(),
        profile: f.binding.profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: producing_origin::cut_on(&f.store.connection, &f.binding.project).unwrap(),
        decision_position: None,
        inventory_root: InventoryRoot::ZERO,
        task_count: exported.tree.tasks.len() as u64,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: InventoryRoot::ZERO,
            task_count: exported.tree.tasks.len() as u64,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: BTreeMap::new(),
        unexported: BTreeSet::new(),
        exported: BTreeMap::new(),
        rewritten: false,
    };
    let tx = f.store.begin_work_mutation().unwrap();
    let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Peer appends a portable decision while keeping all 4 of Host A's activity echoes intact.
    let mut peer_doc = doc_with_activity.clone();
    let dec_id = CanonicalObject::freeze(&"peer-decision-confirmed-pub")
        .unwrap()
        .key()
        .clone();
    let dec_body = "Peer decision imported with active confirmed publication matching baseline";
    peer_doc
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: dec_id.clone(),
            body: dec_body.into(),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/b".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(61),
        });
    let changes = BTreeMap::from([(work_id, Some(peer_doc.clone()))]);
    let empty_shared = BTreeMap::new();
    let empty_discarded = BTreeSet::new();
    let empty_written = BTreeMap::new();
    let empty_memories = BTreeMap::new();
    let empty_mem_opts = BTreeMap::new();

    ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
    let outcome = f
        .store
        .apply_task_sync_folder_delta_with_confirmation(
            &FolderDeltaApply {
                project: &f.binding.project,
                actor: &f.binding.actor,
                profile: &f.binding.profile,
                head: &head_id,
                incoming: FolderSource {
                    commit: "b".repeat(40),
                    inventory_root: InventoryRoot::ZERO,
                    task_count: exported.tree.tasks.len() as u64,
                    task_bytes: 0,
                },
                changes: &changes,
                shared: &empty_shared,
                discarded: &empty_discarded,
                written: &empty_written,
                memories: &empty_memories,
                memory_options: &empty_mem_opts,
                dry_run: false,
                now: at(62),
            },
            None,
            FolderDeltaBasis::Caller,
            false,
            None,
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
            &PendingSelections::default(),
            |_| Ok::<(), StoreError>(()),
        )
        .unwrap();
    assert!(
        outcome
            .result
            .tasks
            .iter()
            .any(|t| t.task == work_id && t.status == crate::storage::TaskSyncTaskStatus::Applied),
        "expected peer decision update to apply cleanly: {:?}",
        outcome.result.tasks
    );
    assert_eq!(
        ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get),
        0,
        "confirmed outgoing publication matching admitted baseline echoes must trigger ZERO local activity replay"
    );
    let (found, _) = f
        .store
        .lookup_planning_decision(&f.binding.project, work_id, &dec_id)
        .unwrap()
        .expect("peer decision must be retrievable by original ID");
    assert_eq!(found.body, dec_body);

    // Tampering with an activity echo on the incoming document must still be refused.
    let mut tampered_tree = exported.tree;
    let tampered_task = tampered_tree
        .tasks
        .iter_mut()
        .find(|t| t.id == work_id)
        .unwrap();
    tampered_task.decisions = peer_doc.decisions;
    let first_notice = tampered_task
        .activity
        .get_mut("box-a")
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    first_notice.state_revision += 5;
    let basis2 = f
        .store
        .export_task_sync_folder(&f.binding.project, &f.binding.profile)
        .unwrap()
        .export_basis;
    let refused = f
        .store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &f.binding.project,
                actor: &f.binding.actor,
                tree: &tampered_tree,
                export_basis: &basis2,
                profile: &f.binding.profile,
                complete: true,
                now: at(63),
            },
            "pub-reuse-tampered",
        )
        .unwrap();
    let task_res = refused.tasks.iter().find(|t| t.task == work_id).unwrap();
    assert_eq!(task_res.status, crate::storage::TaskSyncTaskStatus::Refused);
    assert_eq!(task_res.reason.as_deref(), Some("activity_conflict"));
    assert!(f.store.verify_all().unwrap().is_healthy());
}

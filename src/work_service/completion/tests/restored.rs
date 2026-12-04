use super::*;

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one end-to-end round trip pins multiline work, completion history, and memory bytes"
)]
fn multiline_work_and_memory_save_and_reload_verbatim() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let project = ProjectId("multiline-snapshot".into());
    let source = LocalWorkService::new(
        directory.path().join("source.db"),
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        None,
    );
    let title = "First line\n\tSecond line";
    let note = "Observed one thing\n\tAnd another";
    let completion = "Delivered one thing\n\tAnd another";
    let memory = "Remember one thing\n\tAnd another";
    let root = proposed_root(
        source
            .work_propose(root_input(title, "multiline-root"), at(0))
            .expect("multiline work"),
    );
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-multiline".into(),
            },
            at(1),
        )
        .expect("claim");
    source
        .work_note_on(Some(&root.short_ref), note, &[], at(2))
        .expect("multiline note");
    source
        .remember_project_memory(
            memory.into(),
            Some("multiline-memory".into()),
            false,
            None,
            at(3),
        )
        .expect("multiline memory");
    assert!(matches!(
        source
            .work_complete(completion_input(completion, "complete-multiline"), at(4))
            .expect("multiline completion"),
        WorkCompleteResult::Completed(_)
    ));
    let saved = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(5))
        .expect("save multiline store");
    assert_eq!(saved.document.body.items[0].title, title);
    let WorkGraphSnapshotRecordPayload::Native { history } =
        &saved.document.body.records[0].payload
    else {
        panic!("native history");
    };
    assert!(history.notes.iter().any(|entry| entry.summary == note));
    assert_eq!(
        history
            .completion
            .as_ref()
            .expect("completion proof")
            .summary,
        completion
    );
    let destination = LocalWorkService::new(
        directory.path().join("destination.db"),
        project,
        "destination-agent".into(),
        SessionId("destination-session".into()),
        None,
    );
    destination
        .load_work_graph_snapshot(
            &serde_json::to_vec(&saved.document).expect("bytes"),
            false,
            at(6),
        )
        .expect("load multiline store");
    let saved_again = destination
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(7))
        .expect("save loaded store");
    assert_eq!(saved_again.document.body.items[0].title, title);
    let WorkGraphSnapshotRecordPayload::Restored { canonical_json, .. } =
        &saved_again.document.body.records[0].payload
    else {
        panic!("restored history");
    };
    let record: crate::RestoredRecord =
        serde_json::from_value(canonical_json.clone()).expect("record");
    assert!(
        record
            .history
            .notes
            .iter()
            .any(|entry| entry.summary == note)
    );
    assert_eq!(
        record
            .history
            .completion
            .as_ref()
            .expect("completion proof")
            .summary,
        completion
    );
    let crate::WorkGraphSnapshotMemoryState::Active {
        body: crate::WorkGraphSnapshotText::Present { value },
        ..
    } = &saved_again.document.body.memories[0].state
    else {
        panic!("active memory");
    };
    assert_eq!(value, memory);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario proves a restored child completion satisfies the native parent seal"
)]
fn restored_completed_child_is_bound_into_a_new_parent_seal() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let source_database = directory.path().join("source.sqlite3");
    let destination_database = directory.path().join("destination.sqlite3");
    let project = ProjectId("restored-child-completion".into());
    let source = LocalWorkService::new(
        source_database,
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        Some("protocol-test".into()),
    );
    let root = proposed_root(
        source
            .work_propose(root_input("Restored parent", "restored-parent"), at(0))
            .expect("root"),
    );
    let children = source
        .work_propose(
            WorkProposeInput::Decompose {
                children: vec![WorkChildInput {
                    acceptance_bindings: Vec::new(),
                    evaluation_mode: None,
                    external_ref: None,
                    notes: Vec::new(),
                    key: "required-child".into(),
                    title: "Restored required child".into(),
                    outcome: "child outcome".into(),
                    acceptance: vec!["child accepted".into()],
                    requirement: Some(ChildRequirement::Required),
                    kind: Some(WorkItemKind::Task),
                    priority: Some(1),
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                }],
                prerequisites: Vec::new(),
                idempotency_key: "decompose-restored-parent".into(),
            },
            at(1),
        )
        .expect("decompose root");
    let WorkProposeResult::Decomposition(children) = children else {
        panic!("expected child decomposition");
    };
    let child = &children.children[0];
    source
        .work_focus(&child.short_ref, at(2))
        .expect("focus child");
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-child-before-save".into(),
            },
            at(3),
        )
        .expect("claim child");
    assert!(matches!(
        source
            .work_complete(completion_input("child complete", "complete-child"), at(4))
            .expect("complete child"),
        WorkCompleteResult::Completed(_)
    ));
    let snapshot = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(5))
        .expect("save source graph");
    let bytes = serde_json::to_vec_pretty(&snapshot.document).expect("serialize snapshot");

    let destination = LocalWorkService::new(
        destination_database.clone(),
        project.clone(),
        "destination-agent".into(),
        SessionId("destination-session".into()),
        Some("protocol-test".into()),
    );
    destination
        .load_work_graph_snapshot(&bytes, false, at(6))
        .expect("load graph");
    destination
        .work_focus(&root.short_ref, at(7))
        .expect("focus restored parent");
    destination
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-restored-parent".into(),
            },
            at(8),
        )
        .expect("claim restored parent");
    let completed = destination
        .work_complete(
            completion_input("parent complete", "complete-restored-parent"),
            at(9),
        )
        .expect("complete restored parent");
    let WorkCompleteResult::Completed(completed) = completed else {
        panic!("restored child must satisfy the required-child barrier");
    };
    let late_note = destination
        .work_note_on(
            Some(&root.short_ref),
            "native completion late note",
            &["review:native-note".into()],
            at(10),
        )
        .expect("record native late note");
    let late_note_hash: ObjectId =
        serde_json::from_value(late_note.evidence.result).expect("late note hash");
    let late_gate = destination
        .work_gate_on(
            Some(&root.short_ref),
            "cargo-test",
            &[],
            Some("review:native-gate"),
            at(11),
        )
        .expect("record native late gate");
    let late_gate_hash: ObjectId =
        serde_json::from_value(late_gate.receipt.result).expect("late gate hash");
    let store = SqliteStore::open(destination_database).expect("destination store");
    let seal: CompletionSeal = store
        .get(&completed.seal)
        .expect("read parent seal")
        .expect("parent seal");
    assert!(seal.restored);
    assert_eq!(seal.restored_child_completions.len(), 1);
    let record: crate::RestoredRecord = store
        .get(&seal.restored_child_completions[0])
        .expect("read restored child completion")
        .expect("restored child completion");
    assert_eq!(record.work_id, child.work_id);
    assert!(record.history.completion.is_some());
    let observed = store
        .restored_work_evidence(root.work_id)
        .expect("restored evidence");
    assert!(observed.is_empty(), "{observed:?}");
    let native_evidence = store
        .work_run_evidence(seal.run_id)
        .expect("native run evidence");
    assert!(native_evidence.contains(&late_note_hash));
    assert!(native_evidence.contains(&late_gate_hash));
    assert!(store.verify_all().expect("verify destination").is_healthy());
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the complete restore/reopen/reseal lifecycle proves late evidence uses fresh authority"
)]
fn restored_completed_item_reopens_into_a_fresh_native_run() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let source_database = directory.path().join("source-reopen.sqlite3");
    let destination_database = directory.path().join("destination-reopen.sqlite3");
    let project = ProjectId("restored-reopen".into());
    let source = LocalWorkService::new(
        source_database,
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        Some("protocol-test".into()),
    );
    let root = proposed_root(
        source
            .work_propose(root_input("Completed before save", "completed-root"), at(0))
            .expect("root"),
    );
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-completed-root".into(),
            },
            at(1),
        )
        .expect("claim root");
    assert!(matches!(
        source
            .work_complete(completion_input("complete", "complete-root"), at(2))
            .expect("complete root"),
        WorkCompleteResult::Completed(_)
    ));
    let snapshot = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(3))
        .expect("save completed root");
    let bytes = serde_json::to_vec_pretty(&snapshot.document).expect("serialize snapshot");
    let destination = LocalWorkService::new(
        destination_database.clone(),
        project.clone(),
        "destination-agent".into(),
        SessionId("destination-session".into()),
        Some("protocol-test".into()),
    );
    destination
        .load_work_graph_snapshot(&bytes, false, at(4))
        .expect("load completed root");
    destination
        .work_focus(&root.short_ref, at(5))
        .expect("focus completed root");
    let reopened = destination
        .work_update(
            WorkUpdateInput::Reopen {
                reason: "new native generation".into(),
                idempotency_key: "reopen-restored-root".into(),
            },
            at(6),
        )
        .expect("reopen restored root");
    destination
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-reopened-root".into(),
            },
            at(7),
        )
        .expect("claim reopened root");
    let completed = destination
        .work_complete(
            completion_input("fresh native completion", "complete-reopened-root"),
            at(8),
        )
        .expect("complete reopened root");
    let WorkCompleteResult::Completed(completed) = completed else {
        panic!("reopened root must complete");
    };
    let late_note = destination
        .work_note_on(
            Some(&root.short_ref),
            "late finding on the fresh seal",
            &["review:fresh-seal".into()],
            at(9),
        )
        .expect("record late finding on fresh seal");
    let late_note_hash: ObjectId =
        serde_json::from_value(late_note.evidence.result).expect("late note hash");
    let focus = destination
        .work_focus(&root.short_ref, at(10))
        .expect("focus fresh native completion");
    assert!(!focus.completed_by_record);
    let connection = rusqlite::Connection::open(&destination_database).unwrap();
    let seal_bytes: Vec<u8> = connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [completed.seal.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            "UPDATE objects SET canonical_json = CAST('{}' AS BLOB) WHERE object_id = ?1",
            [completed.seal.as_str()],
        )
        .unwrap();
    let unavailable = destination
        .work_inspect(&root.short_ref, at(10))
        .expect("intact work remains readable with an unavailable origin");
    let value = serde_json::to_value(unavailable).unwrap();
    assert_eq!(
        value["completion_origin_error_class"],
        "stored_json_invalid"
    );
    assert!(value.get("completed_by_record").is_none());
    connection
        .execute(
            "UPDATE objects SET canonical_json = ?2 WHERE object_id = ?1",
            rusqlite::params![completed.seal.as_str(), seal_bytes],
        )
        .unwrap();
    assert_eq!(
        focus
            .latest_evidence_item
            .as_ref()
            .map(|item| &item.evidence),
        Some(&late_note_hash)
    );
    let store = SqliteStore::open(destination_database).expect("destination store");
    let run_id: WorkRunId =
        serde_json::from_value(reopened.receipt.result["run_id"].clone()).expect("reopened run id");
    let run = store.get_work_run(run_id).expect("reopened run");
    assert_eq!(run.work_id, root.work_id);
    assert_eq!(run.state, WorkRunState::Completed);
    let item = store.get_work_item(root.work_id).expect("reopened item");
    assert_eq!(item.lifecycle, WorkLifecycle::Completed);
    assert_eq!(item.active_run_id, None);
    assert!(item.restored);
    assert_eq!(completed.run_id, run.run_id);
    assert!(
        store
            .work_run_evidence(run.run_id)
            .expect("fresh run evidence")
            .contains(&late_note_hash)
    );
    let observed = store
        .restored_work_evidence(root.work_id)
        .expect("restored evidence");
    assert!(observed.is_empty(), "{observed:?}");
    assert!(
        store
            .verify_all()
            .expect("verify reopened graph")
            .is_healthy()
    );
    let second_reopen = destination
        .work_update(
            WorkUpdateInput::Reopen {
                reason: "another native generation".into(),
                idempotency_key: "reopen-restored-root-again".into(),
            },
            at(11),
        )
        .expect("restored-origin root reopens again after native completion");
    let second_run_id: WorkRunId =
        serde_json::from_value(second_reopen.receipt.result["run_id"].clone())
            .expect("second reopened run id");
    let second_run = store.get_work_run(second_run_id).expect("second run");
    assert_eq!(second_run.generation, run.generation + 1);
    assert_ne!(second_run.root_execution_id, run.root_execution_id);
    assert!(
        store
            .verify_all()
            .expect("verify second reopen")
            .is_healthy()
    );
}

#[allow(
    clippy::too_many_lines,
    reason = "shared fixture creates both restored-origin completion histories through the service"
)]
fn restored_native_completed_child(
    directory: &std::path::Path,
    completed_before_save: bool,
) -> (
    LocalWorkService,
    WorkItemSummary,
    WorkDecompositionChildSummary,
) {
    let project = ProjectId("restored-current-authority".into());
    let source = LocalWorkService::new(
        directory.join("source.sqlite3"),
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        Some("protocol-test".into()),
    );
    let parent = proposed_root(
        source
            .work_propose(root_input("Parent", "parent"), at(0))
            .expect("parent"),
    );
    let WorkProposeResult::Decomposition(children) = source
        .work_propose(
            WorkProposeInput::Decompose {
                children: vec![WorkChildInput {
                    acceptance_bindings: Vec::new(),
                    evaluation_mode: None,
                    external_ref: None,
                    notes: Vec::new(),
                    key: "child".into(),
                    title: "Required child".into(),
                    outcome: "Child outcome".into(),
                    acceptance: vec!["Child accepted".into()],
                    requirement: Some(ChildRequirement::Required),
                    kind: None,
                    priority: None,
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                }],
                prerequisites: Vec::new(),
                idempotency_key: "decompose".into(),
            },
            at(1),
        )
        .expect("decompose")
    else {
        panic!("expected children")
    };
    let child = children.children[0].clone();
    if completed_before_save {
        source
            .work_focus(&child.short_ref, at(2))
            .expect("focus source child");
        source
            .work_update(
                WorkUpdateInput::Claim {
                    ttl_seconds: Some(300),
                    recovery_reason: None,
                    idempotency_key: "source-claim".into(),
                },
                at(3),
            )
            .expect("claim source child");
        assert!(matches!(
            source
                .work_complete(
                    completion_input("source child complete", "source-complete"),
                    at(4)
                )
                .expect("complete source child"),
            WorkCompleteResult::Completed(_)
        ));
    }
    let saved = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(5))
        .expect("save");
    let destination = LocalWorkService::new(
        directory.join("destination.sqlite3"),
        project,
        "destination-agent".into(),
        SessionId("destination-session".into()),
        Some("protocol-test".into()),
    );
    destination
        .load_work_graph_snapshot(
            &serde_json::to_vec(&saved.document).expect("snapshot bytes"),
            false,
            at(6),
        )
        .expect("load");
    destination
        .work_focus(&child.short_ref, at(7))
        .expect("focus child");
    if completed_before_save {
        destination
            .work_update(
                WorkUpdateInput::Reopen {
                    reason: "native completion required".into(),
                    idempotency_key: "reopen-child".into(),
                },
                at(8),
            )
            .expect("reopen completed-by-record child");
    }
    destination
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "destination-child-claim".into(),
            },
            at(9),
        )
        .expect("claim restored child");
    assert!(matches!(
        destination
            .work_complete(
                completion_input("native child complete", "native-child-complete"),
                at(10)
            )
            .expect("native completion"),
        WorkCompleteResult::Completed(_)
    ));
    destination
        .work_focus(&parent.short_ref, at(11))
        .expect("focus parent");
    destination
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "destination-parent-claim".into(),
            },
            at(12),
        )
        .expect("claim parent");
    (destination, parent, child)
}

#[test]
fn restored_origin_required_child_reopen_removes_the_native_parent_barrier_credit() {
    let directory = crate::test_support::temp_home().expect("directory");
    let (service, parent, child) = restored_native_completed_child(directory.path(), false);
    service
        .work_focus(&child.short_ref, at(13))
        .expect("focus completed child");
    // The session holds the parent, so the reopen names the child.
    service
        .work_update_on(
            Some(&child.short_ref),
            WorkUpdateInput::Reopen {
                reason: "child needs another pass".into(),
                idempotency_key: "reopen-native-child".into(),
            },
            at(14),
        )
        .expect("reopen native child");
    service
        .work_focus(&parent.short_ref, at(15))
        .expect("focus parent");
    assert!(matches!(
        service.work_complete(completion_input("parent too early", "parent-too-early"), at(16)).expect("typed barrier refusal"),
        WorkCompleteResult::Refused(WorkCompleteRefusal {
            recovery: WorkCompletionRecovery { cause: WorkCompletionRecoveryCause::RequiredChildUnsealed { child: missing }, .. }, ..
        }) if missing == child.work_id
    ));
    let store = SqliteStore::open(directory.path().join("destination.sqlite3")).expect("store");
    let connection = rusqlite::Connection::open(directory.path().join("destination.sqlite3"))
        .expect("connection");
    let child_seals: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM work_root_members member
             JOIN work_root_executions root USING(root_execution_id)
             WHERE root.root_id = ?1 AND json_extract(member.member_json, '$.collection') = 'child_seal'",
            [parent.work_id.0.to_string()],
            |row| row.get(0),
        )
        .expect("root execution projection");
    assert_eq!(child_seals, 0);
    assert!(
        store
            .verify_all()
            .expect("verify reopened child")
            .is_healthy()
    );
}

#[test]
fn restored_native_completion_missing_seal_projection_refuses_evidence_and_parent_seal() {
    let directory = crate::test_support::temp_home().expect("directory");
    let (service, parent, child) = restored_native_completed_child(directory.path(), true);
    let connection = rusqlite::Connection::open(directory.path().join("destination.sqlite3"))
        .expect("connection");
    assert_eq!(
        connection
            .execute(
                "DELETE FROM work_completion_seals WHERE work_id = ?1",
                [child.work_id.0.to_string()]
            )
            .expect("remove seal projection"),
        1
    );
    let objects_before: i64 = connection
        .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
        .expect("object count");
    assert!(matches!(
        service.work_note_on(
            Some(&child.short_ref),
            "must not bind stale history",
            &[],
            at(13)
        ),
        Err(StoreError::InvalidWorkProjection(_))
    ));
    assert!(matches!(
        service.work_gate_on(Some(&child.short_ref), "cargo-test", &[], None, at(14)),
        Err(StoreError::InvalidWorkProjection(_))
    ));
    let objects_after: i64 = connection
        .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
        .expect("object count after refusals");
    assert_eq!(
        objects_after, objects_before,
        "refused evidence must not mint canonical objects"
    );
    service
        .work_focus(&parent.short_ref, at(15))
        .expect("focus parent");
    assert!(matches!(
        service.work_complete(
            completion_input("must not use stale completion", "missing-seal-parent"),
            at(16)
        ),
        Err(StoreError::InvalidWorkProjection(_))
    ));
    let seals: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM work_completion_seals WHERE work_id = ?1",
            [parent.work_id.0.to_string()],
            |row| row.get(0),
        )
        .expect("parent seal count");
    assert_eq!(
        seals, 0,
        "no parent seal may consume the stale restored completion"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario proves late note and gate transitions over restored completion authority"
)]
fn restored_completion_accepts_late_notes_and_gate_transitions() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let source_database = directory.path().join("source-late-findings.sqlite3");
    let destination_database = directory.path().join("destination-late-findings.sqlite3");
    let project = ProjectId("restored-late-findings".into());
    let source = LocalWorkService::new(
        source_database,
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        Some("protocol-test".into()),
    );
    let root = proposed_root(
        source
            .work_propose(
                root_input("Completed before review", "reviewed-root"),
                at(0),
            )
            .expect("root"),
    );
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "claim-reviewed-root".into(),
            },
            at(1),
        )
        .expect("claim root");
    assert!(matches!(
        source
            .work_complete(
                completion_input("complete", "complete-reviewed-root"),
                at(2)
            )
            .expect("complete root"),
        WorkCompleteResult::Completed(_)
    ));
    let snapshot = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(3))
        .expect("save completed root");
    let bytes = serde_json::to_vec_pretty(&snapshot.document).expect("serialize snapshot");
    let destination = LocalWorkService::new(
        destination_database.clone(),
        project.clone(),
        "review-agent".into(),
        SessionId("review-session".into()),
        Some("protocol-test".into()),
    );
    destination
        .load_work_graph_snapshot(&bytes, false, at(4))
        .expect("load completed root");
    destination
        .work_focus(&root.short_ref, at(5))
        .expect("focus completed root");

    let note = destination
        .work_note_on(
            Some(&root.short_ref),
            "late review found one important detail",
            &["review:late-note".into()],
            at(6),
        )
        .expect("append late note");
    let note_hash: ObjectId = serde_json::from_value(note.evidence.result).expect("late note hash");
    let failed_gate = destination
        .work_gate_on(
            Some(&root.short_ref),
            "cargo-test",
            &["late::regression".into()],
            Some("review:failed-gate"),
            at(7),
        )
        .expect("append failed late gate");
    let failed_gate_hash: ObjectId =
        serde_json::from_value(failed_gate.receipt.result).expect("failed gate hash");
    let passed_gate = destination
        .work_gate_on(
            Some(&root.short_ref),
            "cargo-test",
            &[],
            Some("review:passed-gate"),
            at(7),
        )
        .expect("append passing late gate at the same timestamp");
    let passed_gate_hash: ObjectId =
        serde_json::from_value(passed_gate.receipt.result).expect("passed gate hash");

    let store = SqliteStore::open(&destination_database).expect("destination store");
    let evidence = store
        .restored_work_evidence(root.work_id)
        .expect("restored evidence");
    assert_eq!(evidence.len(), 3);
    let failed = evidence
        .iter()
        .find(|(hash, _)| hash == &failed_gate_hash)
        .and_then(|(_, evidence)| evidence.gate.as_ref())
        .expect("failed gate evidence");
    assert!(!failed.passed);
    assert!(failed.previous.is_none());
    let passed = evidence
        .iter()
        .find(|(hash, _)| hash == &passed_gate_hash)
        .and_then(|(_, evidence)| evidence.gate.as_ref())
        .expect("passed gate evidence");
    assert!(passed.passed);
    assert_eq!(passed.previous.as_ref(), Some(&failed_gate_hash));
    let focus = destination
        .work_focus(&root.short_ref, at(8))
        .expect("focus with late findings");
    assert_eq!(focus.evidence_count, 3);
    assert!(
        focus
            .evidence_items
            .iter()
            .any(|item| item.evidence == note_hash)
    );
    assert_eq!(
        focus
            .latest_evidence_item
            .as_ref()
            .and_then(|item| item.gate.as_ref())
            .map(|gate| (gate.name.as_str(), gate.passed)),
        Some(("cargo-test", true))
    );
    assert!(
        !focus
            .omissions
            .iter()
            .any(|omission| { omission.reason == WorkSectionOmissionReason::EvidenceCountLimit })
    );

    let saved_again = destination
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(9))
        .expect("save restored graph with late findings");
    let native_history = saved_again
        .document
        .body
        .records
        .iter()
        .find_map(|record| match &record.payload {
            WorkGraphSnapshotRecordPayload::Native { history }
                if record.work_id == root.work_id =>
            {
                Some(history)
            }
            _ => None,
        })
        .expect("late findings become a native history layer");
    assert_eq!(native_history.notes.len(), 3);
    assert!(native_history.notes.iter().any(|note| {
        note.gate
            .as_ref()
            .is_some_and(|gate| gate.name == "cargo-test" && gate.passed)
    }));
    assert!(native_history.completion.is_some());
    let projection_connection = rusqlite::Connection::open(&destination_database)
        .expect("open restored projection fixture");
    projection_connection
        .execute("DELETE FROM work_restored_evidence", [])
        .expect("remove restored evidence projection");
    projection_connection
        .execute("DELETE FROM work_restored_records", [])
        .expect("remove restored record projection");
    drop(projection_connection);
    drop(store);
    let repair = SqliteStore::repair_rebuildable_projections(&destination_database)
        .expect("repair restored projections from canonical objects");
    assert!(repair.is_healthy(), "{repair:?}");
    let repaired = SqliteStore::open(&destination_database).expect("open repaired store");
    assert_eq!(
        repaired
            .restored_work_evidence(root.work_id)
            .expect("repaired restored evidence")
            .len(),
        3
    );
    assert_eq!(
        repaired
            .work_restored_records(root.work_id)
            .expect("repaired restored records")
            .len(),
        1
    );
    assert!(
        repaired
            .verify_all()
            .expect("verify repaired store")
            .is_healthy()
    );
    let bytes_again =
        serde_json::to_vec_pretty(&saved_again.document).expect("serialize late snapshot");
    let replayed = LocalWorkService::new(
        directory.path().join("replayed-late-findings.sqlite3"),
        project.clone(),
        "replay-agent".into(),
        SessionId("replay-session".into()),
        Some("protocol-test".into()),
    );
    replayed
        .load_work_graph_snapshot(&bytes_again, false, at(10))
        .expect("load graph after late findings were saved");
    let replayed_focus = replayed
        .work_focus(&root.short_ref, at(11))
        .expect("focus replayed completed root");
    assert_eq!(
        replayed_focus.status.work.lifecycle,
        WorkLifecycle::Completed
    );
    assert_eq!(replayed_focus.evidence_count, 0);
    assert!(replayed_focus.restored_history.total >= 4);
    assert!(
        replayed_focus
            .restored_history
            .items
            .iter()
            .any(|entry| entry.kind == "completed")
    );
    assert!(
        repaired
            .verify_all()
            .expect("verify restored late findings")
            .is_healthy()
    );

    // Keep the original bounded-history and repair checks above unchanged;
    // the additional observation is asserted through its own live receipt.
    let operational = rusqlite::Connection::open(&destination_database).expect("operational rows");
    let operation_counts = || {
        ["work_operation_results", "work_protocol_attempts"].map(|table| {
            operational
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("operation count")
        })
    };
    let before_append = operation_counts();
    let repeated_gate = destination
        .work_gate_on(
            Some(&root.short_ref),
            "cargo-test",
            &[],
            Some("review:passed-gate"),
            at(7),
        )
        .expect("identical late gate appends even at the same timestamp");
    let repeated_gate_hash: ObjectId =
        serde_json::from_value(repeated_gate.receipt.result).expect("repeated gate hash");
    assert_ne!(repeated_gate_hash, passed_gate_hash);
    assert_eq!(
        operation_counts(),
        before_append,
        "append-only gates create no unreachable retry rows"
    );
    let evidence = repaired
        .restored_work_evidence(root.work_id)
        .expect("repeated evidence");
    assert_eq!(evidence.len(), 4);
    let repeated = evidence
        .iter()
        .find(|(hash, _)| hash == &repeated_gate_hash)
        .and_then(|(_, evidence)| evidence.gate.as_ref())
        .expect("repeated gate evidence");
    assert!(repeated.passed);
    assert_eq!(repeated.previous.as_ref(), Some(&passed_gate_hash));
    let words = crate::AgentVerbs::new(
        destination_database,
        project,
        "review-agent".into(),
        SessionId("review-session".into()),
        Some("protocol-test".into()),
    );
    let shown = words
        .show(&root.short_ref, at(12))
        .expect("show repeated gates");
    assert_eq!(
        shown.value["notes"]
            .as_array()
            .expect("show notes")
            .iter()
            .filter(|note| note["summary"]
                .as_str()
                .is_some_and(|summary| summary.starts_with("gate cargo-test passed")))
            .count(),
        2,
        "show retains both identical late passing observations"
    );
    assert!(
        repaired
            .verify_all()
            .expect("verify repeated late gate")
            .is_healthy()
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies both restored completion-checkpoint withholding and corrupt-layer partial-view isolation"
)]
fn corrupt_restored_record_preserves_intact_view_and_withholds_only_completion_checkpoints() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let project = ProjectId("restored-isolation".into());
    let source_db = directory.path().join("source.db");
    let source = LocalWorkService::new(
        source_db.clone(),
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        None,
    );
    let root = proposed_root(
        source
            .work_propose(root_input("checkpoint isolation", "cp-iso-root"), at(0))
            .expect("root"),
    );
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "cp-iso-claim".into(),
            },
            at(1),
        )
        .expect("claim");
    // Unrelated earlier checkpoint with the exact same text as the final completion summary.
    source
        .work_update(
            WorkUpdateInput::Checkpoint {
                summary: "Identical summary text".into(),
                evidence: None,
                idempotency_key: "cp-iso-earlier".into(),
            },
            at(2),
        )
        .expect("earlier checkpoint");
    assert!(matches!(
        source
            .work_complete(
                completion_input("Identical summary text", "cp-iso-complete"),
                at(3),
            )
            .expect("complete"),
        WorkCompleteResult::Completed(_)
    ));

    // Correct the completion summary via task-sync exchange.
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        origin_machine: Some("host-a".into()),
    };
    {
        let mut store = crate::SqliteStore::open(&source_db).expect("open source");
        let exported = store
            .export_task_sync_folder(&project, &profile)
            .expect("export");
        let mut incoming = exported.tree;
        incoming
            .tasks
            .iter_mut()
            .find(|task| task.id == root.work_id)
            .unwrap()
            .completion
            .as_mut()
            .unwrap()
            .summary = "Corrected final summary".into();
        let mut importer = crate::ActorContext {
            actor_id: "folder-importer".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(SessionId("folder-importer".into())),
            source_tool: Some("task_sync".into()),
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "correct completion".into(),
        };
        importer.source_tool = Some("task_sync".into());
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project,
                    actor: &importer,
                    tree: &incoming,
                    export_basis: &exported.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(4),
                },
                "cp-iso-correct",
            )
            .expect("correct");
    }

    let saved = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(5))
        .expect("save snapshot");
    let dest_db = directory.path().join("dest.db");
    let dest = LocalWorkService::new(
        dest_db.clone(),
        project.clone(),
        "dest-agent".into(),
        SessionId("dest-session".into()),
        None,
    );
    dest.load_work_graph_snapshot(
        &serde_json::to_vec(&saved.document).expect("bytes"),
        false,
        at(6),
    )
    .expect("load snapshot");

    // Part A: unrelated earlier checkpoint stays visible while completion checkpoint is withheld.
    let dest_store = crate::SqliteStore::open(&dest_db).expect("open dest");
    let history_index = dest_store
        .work_record_index(
            &project,
            root.work_id,
            crate::storage::WorkRecordKind::History,
        )
        .expect("history index");
    let mut visible_checkpoints = Vec::new();
    for entry in &history_index {
        if let crate::storage::WorkRecordContent::InheritedHistory { kind, summary, .. } =
            dest_store
                .work_record_content(&project, root.work_id, entry)
                .expect("history content")
            && kind == "checkpointed"
        {
            visible_checkpoints.push(summary);
        }
    }
    assert_eq!(
        visible_checkpoints
            .iter()
            .filter(|summary| summary.contains("Identical summary text"))
            .count(),
        1,
        "only the unrelated earlier checkpoint should remain visible (completion checkpoint withheld): {visible_checkpoints:?}"
    );
    drop(dest_store);

    // Part B: corrupt an earlier restored record layer (leaving the latest canonical basis intact)
    // -> advisory partial view survives while verify_all stays strict.
    {
        let conn = rusqlite::Connection::open(&dest_db).expect("open raw");
        let earliest_record_id: String = conn
            .query_row(
                "SELECT record_id FROM work_restored_records WHERE work_id = ?1 ORDER BY generation_index ASC LIMIT 1",
                [root.work_id.0.to_string()],
                |row| row.get(0),
            )
            .expect("earliest record id");
        conn.execute(
            "UPDATE objects SET canonical_json = X'7B7D' WHERE object_id = ?1",
            [earliest_record_id],
        )
        .expect("corrupt restored record");
    }
    let partial_focus = dest
        .work_focus(&root.short_ref, at(8))
        .expect("focus must still render intact history with advisory");
    assert!(
        partial_focus.revised_completion_text_error_class.is_some(),
        "advisory error must be surfaced on partial view"
    );
    assert!(
        !partial_focus.restored_history.items.is_empty(),
        "intact restored history layers must still render"
    );
    let words = crate::AgentVerbs::new(
        dest_db.clone(),
        project,
        "review-agent".into(),
        SessionId("review-session".into()),
        Some("protocol-test".into()),
    );
    words
        .show(&root.short_ref, at(8))
        .expect("show must still render intact history with advisory");
    assert!(
        !crate::SqliteStore::open(&dest_db)
            .expect("open")
            .verify_all()
            .expect("doctor")
            .is_healthy(),
        "verify_all must stay strict on corrupt restored record"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end two-native-completions graph transfer verifying per-episode checkpoint withholding"
)]
fn correcting_second_native_completion_after_graph_load_keeps_earlier_completion_checkpoint_visible()
 {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let project = ProjectId("two-native-ep-cp".into());
    let source_db = directory.path().join("source.db");
    let source = LocalWorkService::new(
        source_db.clone(),
        project.clone(),
        "source-agent".into(),
        SessionId("source-session".into()),
        None,
    );
    let root = proposed_root(
        source
            .work_propose(root_input("two native completions", "two-ep-root"), at(0))
            .expect("root"),
    );
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "two-ep-claim-1".into(),
            },
            at(1),
        )
        .expect("claim 1");
    assert!(matches!(
        source
            .work_complete(
                completion_input("First native completion summary", "two-ep-done-1"),
                at(2),
            )
            .expect("complete 1"),
        WorkCompleteResult::Completed(_)
    ));
    // Reopen and complete a second time natively before saving an UNCORRECTED snapshot.
    source
        .work_update(
            WorkUpdateInput::Reopen {
                reason: "Reopen for second native completion".into(),
                idempotency_key: "two-ep-reopen".into(),
            },
            at(3),
        )
        .expect("reopen");
    source
        .work_update(
            WorkUpdateInput::Claim {
                ttl_seconds: Some(300),
                recovery_reason: None,
                idempotency_key: "two-ep-claim-2".into(),
            },
            at(4),
        )
        .expect("claim 2");
    assert!(matches!(
        source
            .work_complete(
                completion_input("Second native completion summary", "two-ep-done-2"),
                at(5),
            )
            .expect("complete 2"),
        WorkCompleteResult::Completed(_)
    ));

    let saved = source
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(6))
        .expect("save uncorrected snapshot");
    let dest_db = directory.path().join("dest.db");
    let dest = LocalWorkService::new(
        dest_db.clone(),
        project.clone(),
        "dest-agent".into(),
        SessionId("dest-session".into()),
        None,
    );
    dest.load_work_graph_snapshot(
        &serde_json::to_vec(&saved.document).expect("bytes"),
        false,
        at(7),
    )
    .expect("load snapshot");

    // Correct ONLY the second completion after loading the graph snapshot.
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        origin_machine: Some("host-b".into()),
    };
    {
        let mut store = crate::SqliteStore::open(&dest_db).expect("open dest");
        let exported = store
            .export_task_sync_folder(&project, &profile)
            .expect("export");
        let mut incoming = exported.tree;
        incoming
            .tasks
            .iter_mut()
            .find(|task| task.id == root.work_id)
            .unwrap()
            .completion
            .as_mut()
            .unwrap()
            .summary = "Second corrected summary".into();
        let importer = crate::ActorContext {
            actor_id: "folder-importer".into(),
            actor_kind: "test_agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(SessionId("folder-importer".into())),
            source_tool: Some("task_sync".into()),
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "correct latest completion only".into(),
        };
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project,
                    actor: &importer,
                    tree: &incoming,
                    export_basis: &exported.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(8),
                },
                "two-ep-correct-second",
            )
            .expect("apply correction");
    }

    // Both record detail and focus view must keep the first completion's checkpoint visible
    // while withholding only the second completion's checkpoint.
    let dest_store = crate::SqliteStore::open(&dest_db).expect("open dest");
    let history_index = dest_store
        .work_record_index(
            &project,
            root.work_id,
            crate::storage::WorkRecordKind::History,
        )
        .expect("history index");
    let mut checkpoints = Vec::new();
    for entry in &history_index {
        if let crate::storage::WorkRecordContent::InheritedHistory { kind, summary, .. } =
            dest_store
                .work_record_content(&project, root.work_id, entry)
                .expect("history content")
            && kind == "checkpointed"
        {
            checkpoints.push(summary);
        }
    }
    assert!(
        checkpoints
            .iter()
            .any(|s| s.contains("First native completion summary")),
        "earlier episode's completion checkpoint must stay visible in record_windows: {checkpoints:?}"
    );
    assert!(
        !checkpoints
            .iter()
            .any(|s| s.contains("Second native completion summary")),
        "corrected episode's completion checkpoint must be withheld in record_windows: {checkpoints:?}"
    );
    assert!(
        checkpoints
            .iter()
            .any(|s| s.contains("Historical completion checkpoint superseded")),
        "corrected episode's completion checkpoint should render placeholder: {checkpoints:?}"
    );
    drop(dest_store);

    // Also verify focus view keeps the earlier episode's checkpoint visible when unclipped,
    // and derives completion episodes once (not 3 times across separate snapshots).
    crate::SqliteStore::reset_completion_episodes_calls();
    let focus = dest.work_focus(&root.short_ref, at(9)).expect("focus");
    let focus_episode_calls = crate::SqliteStore::completion_episodes_calls();
    assert_eq!(
        focus_episode_calls, 1,
        "focus view must compute completion_episodes once in a single snapshot, got {focus_episode_calls}"
    );
    assert!(
        !focus
            .restored_history
            .items
            .iter()
            .any(|entry| entry.summary.contains("Second native completion summary")),
        "focus view must not disclose corrected episode's old checkpoint: {:?}",
        focus.restored_history.items
    );

    // Normal history page entry point: reuse one WorkRecordReader across all rows in the
    // read snapshot so multiple inherited completions + tagged checkpoints do not replay
    // completion_episodes per row.
    crate::SqliteStore::reset_completion_episodes_calls();
    let (_view, window) = dest
        .work_record_window(
            &root.short_ref,
            crate::storage::WorkRecordKind::History,
            None,
            at(9),
        )
        .expect("history window");
    let page_episode_calls = crate::SqliteStore::completion_episodes_calls();
    assert!(
        window.rows.len() >= 4,
        "expected multiple history rows including completions and checkpoints, got {}",
        window.rows.len()
    );
    let row_pairs: Vec<_> = window
        .rows
        .iter()
        .map(|r| (r.kind.as_str(), r.summary.as_str()))
        .collect();
    assert!(
        window.rows.iter().any(|row| row.kind == "checkpointed"
            && row.summary.contains("First native completion summary")),
        "history page must keep earlier episode checkpoint visible: {row_pairs:?}"
    );
    assert!(
        !window.rows.iter().any(|row| matches!(
            row.kind.as_str(),
            "checkpointed" | "completed" | "completed_superseded"
        ) && row
            .summary
            .contains("Second native completion summary")),
        "history page must withhold corrected episode checkpoint and completion: {row_pairs:?}"
    );
    assert_eq!(
        page_episode_calls, 2,
        "history page must compute completion_episodes once for focus + once for the shared WorkRecordReader across all rows, got {page_episode_calls}"
    );
}

#[test]
fn show_view_omits_shared_completion_proof_marker_after_completion_text_correction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let database = dir.path().join("restored-proof-view.db");
    let project = ProjectId("project-restored-proof-view".into());
    let service = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "viewer".into(),
        SessionId("viewer-session".into()),
        Some("test".into()),
    );
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        origin_machine: Some("host-a".into()),
    };
    let work_id = {
        let mut store = SqliteStore::open(&database).expect("open store");
        let created = store
            .create_work(
                &crate::CreateWorkRequest {
                    acceptance_bindings: Vec::new(),
                    evaluation_mode: None,
                    external_ref: None,
                    notes: Vec::new(),
                    project_id: project.clone(),
                    parent_id: None,
                    child_requirement: crate::domain::ChildRequirement::Required,
                    title: "Corrected completion view task".into(),
                    outcome: "Verify corrected completion view".into(),
                    acceptance: vec!["rendered cleanly".into()],
                    kind: crate::domain::WorkItemKind::Task,
                    priority: 1,
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                    origin: crate::domain::WorkOrigin::Local,
                    source_snapshot_id: None,
                    actor: crate::ActorContext {
                        actor_id: "planner".into(),
                        actor_kind: "agent".into(),
                        assurance: crate::domain::AssuranceLevel::Asserted,
                        run_id: None,
                        session_id: Some(SessionId("planner-session".into())),
                        source_tool: None,
                        source_skill: None,
                        provenance_chain: Vec::new(),
                        reason: "create task".into(),
                    },
                    idempotency_key: "view-corr-create".into(),
                    created_at: at(1),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .expect("create work");
        let base1 = store
            .export_task_sync_folder(&project, &profile)
            .expect("export base1");
        let mut completed = base1.tree.clone();
        completed.tasks[0].lifecycle = WorkLifecycle::Completed;
        completed.tasks[0].completion = Some(crate::task_sync::SharedCompletion {
            summary: "Original reported completion summary".into(),
            completed_at: at(5),
            actor: crate::task_sync::SharedActor {
                actor_id: "remote-worker".into(),
                actor_kind: "agent".into(),
            },
        });
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project,
                    actor: &crate::ActorContext {
                        actor_id: "importer".into(),
                        actor_kind: "agent".into(),
                        assurance: crate::domain::AssuranceLevel::Asserted,
                        run_id: None,
                        session_id: Some(SessionId("importer-session".into())),
                        source_tool: None,
                        source_skill: None,
                        provenance_chain: Vec::new(),
                        reason: "import initial reported completion".into(),
                    },
                    tree: &completed,
                    export_basis: &base1.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(6),
                },
                "view-corr-1",
            )
            .expect("apply initial completion");
        let base2 = store
            .export_task_sync_folder(&project, &profile)
            .expect("export base2");
        let mut corrected = base2.tree.clone();
        corrected.tasks[0].completion.as_mut().unwrap().summary =
            "Corrected reported completion summary".into();
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project,
                    actor: &crate::ActorContext {
                        actor_id: "importer".into(),
                        actor_kind: "agent".into(),
                        assurance: crate::domain::AssuranceLevel::Asserted,
                        run_id: None,
                        session_id: Some(SessionId("importer-session".into())),
                        source_tool: None,
                        source_skill: None,
                        provenance_chain: Vec::new(),
                        reason: "import corrected completion summary".into(),
                    },
                    tree: &corrected,
                    export_basis: &base2.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(7),
                },
                "view-corr-2",
            )
            .expect("apply corrected completion");
        created.short_ref
    };
    let focus = service
        .work_focus(&work_id, at(8))
        .expect("focus corrected restored task");
    let kinds: Vec<&str> = focus
        .restored_history
        .items
        .iter()
        .map(|entry| entry.kind.as_str())
        .collect();
    assert!(
        !kinds.contains(&"shared_completion_proof"),
        "restored_history_view must omit internal shared_completion_proof marker: {:?}",
        focus.restored_history.items
    );
    assert!(
        focus.restored_history.items.iter().any(|entry| {
            entry.kind == "shared_completion_text"
                && entry
                    .summary
                    .contains("Corrected reported completion summary")
        }),
        "restored_history_view must display corrected completion text cleanly: {:?}",
        focus.restored_history.items
    );
    let (_view, history_window) = service
        .work_record_window(
            &work_id,
            crate::storage::WorkRecordKind::History,
            None,
            at(8),
        )
        .expect("history window");
    let history_kinds: Vec<&str> = history_window
        .rows
        .iter()
        .map(|row| row.kind.as_str())
        .collect();
    assert!(
        !history_kinds.contains(&"shared_completion_proof"),
        "history window must omit internal shared_completion_proof marker: {history_kinds:?}"
    );
    let latest_record_id: String = {
        let conn = rusqlite::Connection::open(&database).expect("open db");
        conn.query_row(
            "SELECT record_id FROM work_restored_records ORDER BY generation_index DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("latest restored record id")
    };
    let direct_proof_err = service
        .work_note_detail(
            &work_id,
            &format!("{latest_record_id}:event-1"),
            None,
            at(8),
        )
        .err()
        .expect("direct detail read of shared_completion_proof must be refused");
    assert!(
        direct_proof_err
            .to_string()
            .contains("does not belong to this item")
            || direct_proof_err
                .to_string()
                .contains("internal completion proof marker"),
        "direct detail read of shared_completion_proof must be refused: {direct_proof_err}"
    );
}

#[test]
fn restored_history_and_detail_classify_original_superseded_and_reverted_shared_completion_markers()
{
    let temp = crate::test_support::temp_home().expect("temp home");
    let source_db = temp.path().join("source.db");
    let restored_db = temp.path().join("restored.db");
    let project = ProjectId("github.com/example/marker-history".into());
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        origin_machine: Some("host-a".into()),
    };
    let importer_actor = crate::ActorContext {
        actor_id: "importer".into(),
        actor_kind: "agent".into(),
        assurance: crate::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(SessionId("importer-session".into())),
        source_tool: None,
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "apply shared completion correction".into(),
    };
    let source_service = LocalWorkService::new(
        source_db.clone(),
        project.clone(),
        "planner".into(),
        SessionId("planner-session".into()),
        Some("test".into()),
    );
    let dest_service = LocalWorkService::new(
        restored_db,
        project.clone(),
        "reader".into(),
        SessionId("reader-session".into()),
        Some("test".into()),
    );

    let (edited_ref, reverted_ref) = {
        let mut store = SqliteStore::open(&source_db).expect("open source");
        let make_task = |store: &mut SqliteStore, title: &str, second: i64, key: &str| {
            store
                .create_work(
                    &crate::CreateWorkRequest {
                        acceptance_bindings: Vec::new(),
                        evaluation_mode: None,
                        external_ref: None,
                        notes: Vec::new(),
                        project_id: project.clone(),
                        parent_id: None,
                        child_requirement: crate::domain::ChildRequirement::Required,
                        title: title.into(),
                        outcome: format!("Outcome for {title}"),
                        acceptance: vec!["done".into()],
                        kind: crate::domain::WorkItemKind::Task,
                        priority: 1,
                        labels: Vec::new(),
                        assigned_to: None,
                        deferred_until: None,
                        origin: crate::domain::WorkOrigin::Local,
                        source_snapshot_id: None,
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: None,
                            session_id: Some(SessionId("planner-session".into())),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "create task".into(),
                        },
                        idempotency_key: format!("{key}-create"),
                        created_at: at(second),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .expect("create")
        };

        let edited = make_task(&mut store, "Edited marker history", 1, "edited");
        let reverted = make_task(&mut store, "Reverted marker history", 2, "reverted");

        let apply_completions = |store: &mut SqliteStore,
                                 edited_sum: &str,
                                 reverted_sum: &str,
                                 second: i64,
                                 key: &str| {
            let base = store
                .export_task_sync_folder(&project, &profile)
                .expect("export");
            let mut tree = base.tree.clone();
            for task in &mut tree.tasks {
                task.lifecycle = WorkLifecycle::Completed;
                let (summary, completed_at) = if task.id == edited.work_id {
                    (edited_sum.to_owned(), at(5))
                } else {
                    (reverted_sum.to_owned(), at(6))
                };
                task.completion = Some(crate::task_sync::SharedCompletion {
                    summary,
                    completed_at,
                    actor: crate::task_sync::SharedActor {
                        actor_id: "completer-one".into(),
                        actor_kind: "agent".into(),
                    },
                });
            }
            store
                .apply_task_sync_folder(
                    crate::storage::TaskSyncFolderApply {
                        project: &project,
                        actor: &importer_actor,
                        tree: &tree,
                        export_basis: &base.export_basis,
                        profile: &profile,
                        complete: true,
                        now: at(second),
                    },
                    key,
                )
                .expect("apply");
        };

        // Initial completion on both tasks.
        apply_completions(
            &mut store,
            "edited original completion",
            "reverted original completion",
            7,
            "mh-0",
        );
        // First edit: original -> mid / original -> wrong.
        apply_completions(
            &mut store,
            "edited mid text",
            "reverted wrong text",
            8,
            "mh-1",
        );
        // Second edit: mid -> final / wrong -> original (revert).
        apply_completions(
            &mut store,
            "edited final text",
            "reverted original completion",
            9,
            "mh-2",
        );
        (edited.short_ref, reverted.short_ref)
    };

    let saved = source_service
        .save_work_graph_snapshot(None, WorkGraphSnapshotDestinationKind::Stdout, at(22))
        .expect("save snapshot");
    let bytes = serde_json::to_vec_pretty(&saved.document).expect("serialize snapshot");
    dest_service
        .load_work_graph_snapshot(&bytes, false, at(23))
        .expect("load snapshot");

    // 1) Edited task: verify focus preview leaks zero superseded text and classifies
    //    the newest markers, and full history window + detail classify ALL three markers:
    //    original -> SupersededOriginal (redacted, original actor),
    //    mid -> SupersededEdit (redacted, unrecorded actor),
    //    final -> SharedEdit ("edited final text", unrecorded actor).
    let edited_focus = dest_service
        .work_focus(&edited_ref, at(24))
        .expect("focus edited");
    assert!(
        !edited_focus.restored_history.items.iter().any(|entry| {
            entry.summary.contains("edited original completion")
                || entry.summary.contains("edited mid text")
        }),
        "superseded marker prose must not leak into restored_history: {:?}",
        edited_focus.restored_history.items
    );
    assert!(
        edited_focus.restored_history.items.iter().any(|entry| {
            entry.kind == "completed_superseded" && entry.actor.actor_id == "unrecorded"
        }),
        "superseded intermediate edit marker must keep unrecorded editor in focus preview: {:?}",
        edited_focus.restored_history.items
    );
    assert!(
        edited_focus.restored_history.items.iter().any(|entry| {
            entry.kind == "shared_completion_text"
                && entry.summary.contains("edited final text")
                && entry.actor.actor_id == "unrecorded"
        }),
        "final active edit marker must remain shared_completion_text: {:?}",
        edited_focus.restored_history.items
    );

    let (_, edited_window) = dest_service
        .work_record_window(
            &edited_ref,
            crate::storage::WorkRecordKind::History,
            None,
            at(24),
        )
        .expect("edited history window");
    let mut edited_saw_superseded_original = false;
    let mut edited_saw_superseded_edit = false;
    let mut edited_saw_active_edit = false;
    for row in &edited_window.rows {
        let (_, detail, _) = dest_service
            .work_note_detail(&edited_ref, &row.locator, None, at(24))
            .expect("detail");
        let member_json = detail.member.as_ref().map_or_default(ToString::to_string);
        assert!(
            !detail.summary.contains("edited original completion")
                && !detail.summary.contains("edited mid text")
                && !member_json.contains("edited original completion")
                && !member_json.contains("edited mid text"),
            "superseded marker prose must not leak into history detail {}: summary={} member={}",
            row.locator,
            detail.summary,
            member_json
        );
        if detail.kind == "completed_superseded" && detail.actor.actor_id == "completer-one" {
            edited_saw_superseded_original = true;
        }
        if detail.kind == "completed_superseded" && detail.actor.actor_id == "unrecorded" {
            edited_saw_superseded_edit = true;
        }
        if detail.kind == "shared_completion_text"
            && detail.actor.actor_id == "unrecorded"
            && member_json.contains("edited final text")
        {
            edited_saw_active_edit = true;
        }
    }
    assert!(
        edited_saw_superseded_original && edited_saw_superseded_edit && edited_saw_active_edit,
        "edited history detail must preserve original provenance and classify superseded/active markers"
    );

    // 2) Reverted task: focus preview leaks zero superseded wrong text, and full history
    //    window + detail classify ALL three markers:
    //    first original marker -> Original (kind "original_completion_text", completer actor),
    //    middle wrong marker -> SupersededEdit (redacted, unrecorded actor),
    //    final revert marker -> SharedEdit ("reverted original completion", unrecorded actor).
    let reverted_focus = dest_service
        .work_focus(&reverted_ref, at(24))
        .expect("focus reverted");
    assert!(
        !reverted_focus
            .restored_history
            .items
            .iter()
            .any(|entry| entry.summary.contains("reverted wrong text")),
        "superseded wrong edit must not leak into reverted restored_history: {:?}",
        reverted_focus.restored_history.items
    );
    assert!(
        reverted_focus.restored_history.items.iter().any(|entry| {
            entry.kind == "completed_superseded" && entry.actor.actor_id == "unrecorded"
        }),
        "superseded wrong edit marker must be labeled completed_superseded: {:?}",
        reverted_focus.restored_history.items
    );
    assert!(
        reverted_focus.restored_history.items.iter().any(|entry| {
            entry.kind == "shared_completion_text"
                && entry.summary.contains("reverted original completion")
                && entry.actor.actor_id == "unrecorded"
        }),
        "revert edit marker must stay shared_completion_text with unrecorded editor: {:?}",
        reverted_focus.restored_history.items
    );
    // Also verify `work_focus` directly renders `original_completion_text` with completer
    // provenance in a compact 1-item snapshot where `reverted`'s 4-entry preview window
    // retains the original marker without truncation.
    assert_compact_reverted_focus_original_marker(temp.path(), &saved.document, &reverted_ref);
    let (_, reverted_window) = dest_service
        .work_record_window(
            &reverted_ref,
            crate::storage::WorkRecordKind::History,
            None,
            at(24),
        )
        .expect("reverted history window");
    let mut reverted_saw_original = false;
    let mut reverted_saw_superseded_wrong = false;
    let mut reverted_saw_revert_edit = false;
    for row in &reverted_window.rows {
        let (_, detail, _) = dest_service
            .work_note_detail(&reverted_ref, &row.locator, None, at(24))
            .expect("detail");
        let member_json = detail.member.as_ref().map_or_default(ToString::to_string);
        assert!(
            !detail.summary.contains("reverted wrong text")
                && !member_json.contains("reverted wrong text"),
            "superseded wrong edit must not leak into history detail {}: summary={} member={}",
            row.locator,
            detail.summary,
            member_json
        );
        if row.locator.contains(":event-")
            && detail.kind == "original_completion_text"
            && detail.actor.actor_id == "completer-one"
            && detail.summary.contains("reverted original completion")
        {
            reverted_saw_original = true;
        }
        if detail.kind == "completed_superseded" && detail.actor.actor_id == "unrecorded" {
            reverted_saw_superseded_wrong = true;
        }
        if detail.kind == "shared_completion_text"
            && detail.actor.actor_id == "unrecorded"
            && member_json.contains("reverted original completion")
        {
            reverted_saw_revert_edit = true;
        }
    }
    assert!(
        reverted_saw_original && reverted_saw_superseded_wrong && reverted_saw_revert_edit,
        "reverted history detail must preserve original provenance and classify superseded/revert markers"
    );
}

fn assert_compact_reverted_focus_original_marker(
    dir: &std::path::Path,
    document: &crate::WorkGraphSnapshotDocument,
    reverted_ref: &str,
) {
    let compact_db = dir.join("compact-reverted.db");
    let compact_service = LocalWorkService::new(
        compact_db,
        ProjectId("github.com/example/marker-history".into()),
        "reader".into(),
        SessionId("reader-session".into()),
        Some("test".into()),
    );
    let mut compact_doc = document.clone();
    let reverted_work_id = compact_doc
        .body
        .items
        .iter()
        .find(|item| item.short_ref == reverted_ref)
        .expect("reverted item")
        .work_id;
    compact_doc
        .body
        .items
        .retain(|item| item.work_id == reverted_work_id);
    let mut single_layer = compact_doc
        .body
        .records
        .iter()
        .find(|rec| {
            rec.work_id == reverted_work_id
                && matches!(
                    &rec.payload,
                    crate::WorkGraphSnapshotRecordPayload::Native { history }
                        if history.events.iter().any(|ev| ev.kind == "shared_completion_text")
                )
        })
        .expect("reverted marker layer")
        .clone();
    single_layer.generation_index = 0;
    compact_doc.body.records = vec![single_layer];
    compact_doc.body.summary.section_counts.items = 1;
    compact_doc.body.summary.section_counts.records = 1;
    compact_doc.manifest.summary = compact_doc.body.summary.clone();
    compact_doc.manifest.body_sha256 = crate::CanonicalObject::freeze(&compact_doc.body)
        .expect("freeze compact body")
        .key()
        .clone();
    let compact_bytes = serde_json::to_vec_pretty(&compact_doc).expect("serialize compact");
    compact_service
        .load_work_graph_snapshot(&compact_bytes, false, at(25))
        .expect("load compact snapshot");
    let compact_focus = compact_service
        .work_focus(reverted_ref, at(26))
        .expect("focus compact reverted");
    assert!(
        compact_focus.restored_history.items.iter().any(|entry| {
            entry.kind == "original_completion_text"
                && entry.actor.actor_id == "completer-one"
                && entry.summary.contains("reverted original completion")
        }),
        "work_focus must render unsuperseded original marker as original_completion_text with completer provenance: {:?}",
        compact_focus.restored_history.items
    );
}

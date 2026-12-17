use super::*;
use crate::domain::{RecordWorkObservationRequest, SessionId};
use crate::storage::work::task_sync::folder::TaskSyncFolderApply;
use crate::task_sync::progress::ExportProfile;
use crate::verbs::{AgentVerbs, DoneInput, NoteInput, ShowInput};
use crate::work_service::LocalWorkService;

fn apply_tree(
    store: &mut SqliteStore,
    project: &ProjectId,
    tree: &TaskTree,
    include_notes: bool,
    machine: Option<&str>,
    key: &str,
    minute: i64,
) -> Result<crate::storage::TaskSyncImportResult, StoreError> {
    let profile = ExportProfile {
        include_notes,
        origin_machine: machine.map(str::to_owned),
    };
    let basis = store
        .export_task_sync_folder(project, &profile)?
        .export_basis;
    store.apply_task_sync_folder(
        TaskSyncFolderApply {
            project,
            actor: &actor("importer"),
            tree,
            export_basis: &basis,
            profile: &profile,
            complete: true,
            now: at(minute),
        },
        key,
    )
}

fn verbs_for(
    db: &std::path::Path,
    project: &ProjectId,
    actor_name: &str,
    session_name: &str,
    mcp: bool,
) -> AgentVerbs {
    let verbs = AgentVerbs::new(
        db.to_path_buf(),
        project.clone(),
        actor_name.into(),
        SessionId(session_name.into()),
        None,
    );
    if mcp {
        verbs.with_mcp_argument_names()
    } else {
        verbs
    }
}

/// Isolated synthetic test 1: distinguishes original-ID resolution from
/// transport eligibility. With notes already admitted on the receiving store
/// (both initial import and late arrival after the task existed), looking up
/// the note by its task and full original ID must succeed while preserving its
/// local member locator.
#[test]
fn admitted_shared_note_resolves_by_full_original_id_on_initial_and_late_import() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request("decision-lookup", "Task with architect note", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_obs = producer
        .record_work_observation(
            &RecordWorkObservationRequest {
                status: false,
                project_id: work.project_id.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect".into()),
                summary: "Initial non-holder architect observation".into(),
                refs: vec![],
                actor: crate::domain::non_holder_note_actor(actor("architect")),
                idempotency_key: "arch-initial".into(),
                recorded_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let exported_initial = producer
        .export_task_tree_with_notes(&work.project_id, "host-A")
        .unwrap();
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &work.project_id,
        &exported_initial.tree,
        true,
        Some("host-B"),
        "initial-sync",
        3,
    )
    .unwrap();

    let late_obs = producer
        .record_work_observation(
            &RecordWorkObservationRequest {
                status: false,
                project_id: work.project_id.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect".into()),
                summary: "Late non-holder architect observation".into(),
                refs: vec![],
                actor: crate::domain::non_holder_note_actor(actor("architect")),
                idempotency_key: "arch-late".into(),
                recorded_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let exported_late = producer
        .export_task_tree_with_notes(&work.project_id, "host-A")
        .unwrap();
    apply_tree(
        &mut receiver,
        &work.project_id,
        &exported_late.tree,
        true,
        Some("host-B"),
        "late-sync",
        5,
    )
    .unwrap();
    drop(receiver);

    let service = LocalWorkService::new(
        receiver_db,
        work.project_id.clone(),
        "coder".into(),
        SessionId("coder".into()),
        None,
    );
    let (_, initial_row, _) = service
        .work_note_detail(&work.short_ref, initial_obs.evidence.as_str(), None, at(10))
        .expect("initial imported shared note should resolve by full original ID");
    assert_eq!(
        initial_row.summary,
        "Initial non-holder architect observation"
    );
    assert!(
        initial_row.locator.contains(':'),
        "local inherited member locator must be preserved: {}",
        initial_row.locator
    );
    let (_, late_row, _) = service
        .work_note_detail(&work.short_ref, late_obs.evidence.as_str(), None, at(10))
        .expect("late admitted shared note should resolve by full original ID");
    assert_eq!(late_row.summary, "Late non-holder architect observation");
    assert!(
        late_row.locator.contains(":shared-note-"),
        "local shared-note member locator must be preserved: {}",
        late_row.locator
    );
}

/// Isolated synthetic test 2: proves that with broad work-note export off
/// (`notes_included = false`), an ordinary non-holder Architect observation
/// stays strictly local and is not exported (confirming an alias alone cannot
/// deliver an unshared local observation).
#[test]
fn ordinary_non_holder_observation_stays_local_when_notes_export_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request("decision-transport", "Task under notes-off profile", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let local_obs = producer
        .record_work_observation(
            &RecordWorkObservationRequest {
                status: false,
                project_id: work.project_id.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect".into()),
                summary: "Inspect src/task_sync/notes.rs on f46b036f before editing".into(),
                refs: vec![],
                actor: crate::domain::non_holder_note_actor(actor("architect")),
                idempotency_key: "arch-local-only".into(),
                recorded_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let exported = producer.export_task_tree(&work.project_id).unwrap();
    assert!(!exported.project.notes_included);
    assert!(exported.tasks[0].notes.is_empty());
    assert!(exported.tasks[0].decisions.is_empty());
    let wire_docs = exported.documents().unwrap();
    let task_json =
        std::str::from_utf8(&wire_docs[&format!("tasks/{}.json", work.work_id.0)]).unwrap();
    assert!(
        !task_json.contains("\"decisions\""),
        "legacy tasks without decisions must omit the decisions field on the wire: {task_json}"
    );

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &work.project_id,
        &exported,
        false,
        None,
        "notes-off-sync",
        2,
    )
    .unwrap();
    drop(receiver);

    let service = LocalWorkService::new(
        receiver_db,
        work.project_id.clone(),
        "coder".into(),
        SessionId("coder".into()),
        None,
    );
    let err = service
        .work_note_detail(&work.short_ref, local_obs.evidence.as_str(), None, at(10))
        .err()
        .expect("unshared local-only observation must not appear on receiver");
    assert_eq!(
        crate::store_error_value(&err)["error"]["code"],
        "work_note_reference_invalid"
    );
}

/// End-to-end portable planning decision workflow across two independent stores
/// with `notes_included = false`, covering non-holder authoring, repo paths and
/// commit hex in decision prose, CLI and MCP retrieval, late arrival after
/// import, retry idempotence, and survival across another native edit.
#[test]
fn portable_planning_decision_round_trips_with_notes_off_via_cli_and_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-e2e".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Architectural decision task", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(producer);

    let architect_cli = verbs_for(&producer_db, &project, "architect/main", "arch-1", false);
    // Ordinary non-holder note must stay strictly local when notes export is off.
    let local_note = architect_cli
        .note(
            &NoteInput {
                status: false,
                decision: false,
                work_ref: Some(work.short_ref.clone()),
                text: "Private scratchpad note that must stay local".into(),
                refs: vec![],
            },
            at(1),
        )
        .unwrap();
    let local_note_id = local_note.value["evidence"].as_str().unwrap().to_owned();

    let initial_body = "Use src/task_sync/notes.rs with commit f46b036f01234567 and ref 0123456789abcdef0123456789abcdef";
    let initial_receipt = architect_cli
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(work.short_ref.clone()),
                text: initial_body.into(),
                refs: vec![],
            },
            at(2),
        )
        .unwrap();
    let initial_decision_id = initial_receipt.value["evidence"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(initial_receipt.value["decision"], serde_json::json!(true));
    assert_eq!(initial_receipt.value["shareable"], serde_json::json!(true));
    assert!(
        initial_receipt.value["full_detail"]
            .as_str()
            .unwrap()
            .contains(&format!("--note {initial_decision_id}")),
        "decision receipt full_detail must point to --note <id>, not --notes: {}",
        initial_receipt.value["full_detail"]
    );
    let receipt_text = initial_receipt.text();
    assert!(
        receipt_text.contains("syncs") && receipt_text.contains("public"),
        "decision authoring receipt must disclose sync/public visibility: {receipt_text}"
    );

    // Export with broad work-note export OFF (notes_included: false).
    let producer = SqliteStore::open(&producer_db).unwrap();
    let exported_initial = producer.export_task_tree(&project).unwrap();
    assert!(!exported_initial.project.notes_included);
    assert!(exported_initial.tasks[0].notes.is_empty());
    assert_eq!(exported_initial.tasks[0].decisions.len(), 1);
    let wire_docs = exported_initial.documents().unwrap();
    let wire_json =
        std::str::from_utf8(&wire_docs[&format!("tasks/{}.json", work.work_id.0)]).unwrap();
    assert!(
        !wire_json.contains("origin_machine"),
        "SharedDecision must carry no origin_machine field: {wire_json}"
    );
    assert!(
        !wire_json.contains("Private scratchpad note"),
        "ordinary local note must not leak into notes-off export"
    );
    assert!(producer.verify_all().unwrap().is_healthy());
    drop(producer);

    // Apply initial exchange on independent receiver store (notes_included: false).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported_initial,
        false,
        None,
        "sync-1",
        3,
    )
    .unwrap();
    // Retry identical exchange: idempotent and preserves decision.
    apply_tree(
        &mut receiver,
        &project,
        &exported_initial,
        false,
        None,
        "sync-1-retry",
        4,
    )
    .unwrap();
    assert!(receiver.verify_all().unwrap().is_healthy());
    drop(receiver);

    // Retrieve on receiver through BOTH CLI and MCP using task UUID and short_ref.
    let coder_cli = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", false);
    let coder_mcp = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", true);

    let cli_detail = coder_cli
        .show_records(
            &work.work_id.0.to_string(),
            &ShowInput {
                note: Some(initial_decision_id.clone()),
                ..Default::default()
            },
            at(5),
        )
        .unwrap();
    assert_eq!(cli_detail.value["note"]["kind"], "decision");
    assert_eq!(cli_detail.value["note"]["locator"], initial_decision_id);
    assert_eq!(cli_detail.value["note"]["original_id"], initial_decision_id);
    assert_eq!(cli_detail.value["note"]["summary"], initial_body);
    assert_eq!(
        cli_detail.value["note"]["created_at"],
        serde_json::json!(at(2))
    );
    let recv_service = LocalWorkService::new(
        receiver_db.clone(),
        project.clone(),
        "coder/linux".into(),
        SessionId("coder-1".into()),
        None,
    );
    let (_, raw_initial_row, _) = recv_service
        .work_note_detail(&work.short_ref, &initial_decision_id, None, at(5))
        .unwrap();
    assert_eq!(raw_initial_row.actor.actor_id, "architect/main");
    assert_eq!(raw_initial_row.recorded_at, at(2));

    let mcp_detail = coder_mcp
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(initial_decision_id.clone()),
                ..Default::default()
            },
            at(5),
        )
        .unwrap();
    assert_eq!(mcp_detail.value["note"]["summary"], initial_body);
    assert_eq!(mcp_detail.value["note"]["original_id"], initial_decision_id);
    assert_eq!(
        mcp_detail.value["note"]["by"],
        cli_detail.value["note"]["by"]
    );

    // Local-only ordinary note from producer must NOT be present on receiver.
    assert!(
        coder_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(local_note_id),
                    ..Default::default()
                },
                at(5),
            )
            .is_err()
    );

    // Receiver performs a native edit (claims task + records local note + revises title).
    coder_cli
        .claim(
            crate::verbs::ClaimInput {
                work_ref: work.short_ref.clone(),
                ttl_seconds: None,
                recover: None,
            },
            at(6),
        )
        .unwrap();
    coder_cli
        .note(
            &NoteInput {
                status: false,
                decision: false,
                work_ref: Some(work.short_ref.clone()),
                text: "Receiver local implementation note".into(),
                refs: vec![],
            },
            at(7),
        )
        .unwrap();

    // Non-holder Architect records a LATE decision AFTER task arrived on receiver.
    let late_body = "Late addendum: keep src/storage/work/decision.rs zero-DDL on 99887766aabbccdd";
    let architect_mcp = verbs_for(&producer_db, &project, "architect/main", "arch-2", true);
    let late_receipt = architect_mcp
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(work.short_ref.clone()),
                text: late_body.into(),
                refs: vec![],
            },
            at(8),
        )
        .unwrap();
    let late_decision_id = late_receipt.value["evidence"].as_str().unwrap().to_owned();
    assert_ne!(late_decision_id, initial_decision_id);

    // Verify `next` on producer does NOT expand decision body prose.
    let producer_next = architect_cli
        .next(
            &crate::verbs::NextInput {
                limit: None,
                peek: true,
                verbose: true,
                context_generation: None,
            },
            at(9),
        )
        .unwrap();
    let next_json = serde_json::to_string(&producer_next.value).unwrap();
    assert!(
        !next_json.contains(initial_body) && !next_json.contains(late_body),
        "initial context / next must not expand decision bodies: {next_json}"
    );

    // Export and apply late decision while receiver holds live claim & local edit.
    let producer = SqliteStore::open(&producer_db).unwrap();
    let exported_late = producer.export_task_tree(&project).unwrap();
    assert!(!exported_late.project.notes_included);
    assert!(exported_late.tasks[0].notes.is_empty());
    assert_eq!(exported_late.tasks[0].decisions.len(), 2);
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported_late,
        false,
        None,
        "sync-2-late",
        10,
    )
    .unwrap();
    assert!(receiver.verify_all().unwrap().is_healthy());
    // Re-exporting from receiver must retain BOTH decisions without dropping either.
    let receiver_reexport = receiver.export_task_tree(&project).unwrap();
    assert!(!receiver_reexport.project.notes_included);
    assert!(receiver_reexport.tasks[0].notes.is_empty());
    assert_eq!(receiver_reexport.tasks[0].decisions.len(), 2);
    drop(receiver);

    // Both initial and late decisions resolve cleanly on receiver by full original ID.
    let initial_after = coder_cli
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(initial_decision_id.clone()),
                ..Default::default()
            },
            at(11),
        )
        .unwrap();
    assert_eq!(initial_after.value["note"]["summary"], initial_body);
    let late_after = coder_mcp
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(late_decision_id.clone()),
                ..Default::default()
            },
            at(11),
        )
        .unwrap();
    assert_eq!(late_after.value["note"]["summary"], late_body);
    assert_eq!(late_after.value["note"]["original_id"], late_decision_id);
    assert_eq!(
        late_after.value["note"]["created_at"],
        serde_json::json!(at(8))
    );
}

/// TermAl acceptance-evidence isolation proof (architectural boundary):
/// adding and syncing portable planning decisions MUST leave `show --notes`,
/// `show --notes --gates` `notes[]`, `notes_window.total`, `work.revision`,
/// `acceptance_basis`, and criterion-link refusal unchanged on BOTH producer
/// and receiver.
#[test]
fn portable_planning_decision_never_enters_notes_catalog_or_acceptance_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-isolation".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Isolated acceptance boundary task", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let baseline_export = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &baseline_export,
        false,
        None,
        "base-sync",
        1,
    )
    .unwrap();
    drop(receiver);

    let prod_verbs = verbs_for(&producer_db, &project, "architect/main", "arch-1", false);
    let recv_verbs = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", false);

    let snapshot_acceptance_surface = |verbs: &AgentVerbs, minute: i64| {
        let show = verbs.show(&work.short_ref, at(minute)).unwrap();
        let notes_gates = verbs
            .show_records(
                &work.short_ref,
                &ShowInput {
                    notes: true,
                    gates: true,
                    ..Default::default()
                },
                at(minute),
            )
            .unwrap();
        (
            show.value["work"]["revision"].clone(),
            show.value["acceptance_basis"].clone(),
            notes_gates.value["notes"].clone(),
            notes_gates.value["notes_window"]["total"].clone(),
            notes_gates.value["notes_window"]["families"].clone(),
        )
    };

    let prod_before = snapshot_acceptance_surface(&prod_verbs, 2);
    let recv_before = snapshot_acceptance_surface(&recv_verbs, 2);

    let decision_receipt = prod_verbs
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(work.short_ref.clone()),
                text: "Binding decision that must never become acceptance evidence".into(),
                refs: vec![],
            },
            at(3),
        )
        .unwrap();
    let decision_id = decision_receipt.value["evidence"]
        .as_str()
        .unwrap()
        .to_owned();

    let prod_after = snapshot_acceptance_surface(&prod_verbs, 4);
    assert_eq!(
        prod_before, prod_after,
        "producer show --notes --gates and acceptance basis must be unchanged by a planning decision"
    );

    let producer = SqliteStore::open(&producer_db).unwrap();
    let exported = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported,
        false,
        None,
        "decision-sync",
        5,
    )
    .unwrap();
    drop(receiver);

    let recv_after = snapshot_acceptance_surface(&recv_verbs, 6);
    assert_eq!(
        recv_before, recv_after,
        "receiver show --notes --gates and acceptance basis must be unchanged by an imported planning decision"
    );

    // Attempting to cite a planning decision as criterion evidence in `done --link` must fail.
    recv_verbs
        .claim(
            crate::verbs::ClaimInput {
                work_ref: work.short_ref.clone(),
                ttl_seconds: None,
                recover: None,
            },
            at(7),
        )
        .unwrap();
    let show_claimed = recv_verbs.show(&work.short_ref, at(7)).unwrap();
    let basis = show_claimed.value["acceptance_basis"].as_i64().unwrap();
    let done_err = recv_verbs
        .done(
            DoneInput {
                links: vec![crate::work_service::WorkCriterionLinkInput {
                    criterion: 1,
                    locator: decision_id,
                }],
                link_basis: Some(basis),
                work_ref: Some(work.short_ref.clone()),
                summary: Some("Attempt to cite planning decision as evidence".into()),
                ..Default::default()
            },
            at(8),
        )
        .err()
        .expect("planning decision must not be accepted as a completion evidence link");
    assert_eq!(
        crate::store_error_value(&done_err.error)["error"]["code"],
        "work_criterion_link_invalid"
    );
}

#[test]
fn portable_planning_decision_refuses_ineligible_uses_and_restricted_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let project = ProjectId("decision-refusals".into());
    let mut store = SqliteStore::open(&db).unwrap();
    let open = store
        .create_work(
            &root_request(&project.0, "Open task", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut restricted_req = root_request(&project.0, "Secret task", 0);
    restricted_req.labels = vec!["restricted".into()];
    let restricted_task = store
        .create_work(&restricted_req, &crate::DevelopmentNoopRedactor)
        .unwrap();
    drop(store);

    let cli = verbs_for(&db, &project, "architect/main", "arch-1", false);
    let mcp = verbs_for(&db, &project, "architect/main", "arch-1", true);

    // Mutually exclusive with --status / status.
    let cli_status_err = cli
        .note(
            &NoteInput {
                status: true,
                decision: true,
                work_ref: Some(open.short_ref.clone()),
                text: "Invalid combo".into(),
                refs: vec![],
            },
            at(1),
        )
        .err()
        .expect("--decision + --status must refuse");
    assert!(
        cli_status_err.error.to_string().contains("--decision")
            && cli_status_err.error.to_string().contains("--status")
    );
    let mcp_status_err = mcp
        .note(
            &NoteInput {
                status: true,
                decision: true,
                work_ref: Some(open.short_ref.clone()),
                text: "Invalid combo".into(),
                refs: vec![],
            },
            at(1),
        )
        .err()
        .expect("decision + status must refuse");
    assert!(mcp_status_err.error.to_string().contains("--decision"));
    assert_eq!(
        crate::verbs::respell(
            crate::argument_names::ArgumentNames::Mcp,
            &mcp_status_err.error.to_string(),
        ),
        "local work input is invalid: decision cannot be combined with status"
    );

    // Mutually exclusive with --ref / refs.
    let ref_err = cli
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(open.short_ref.clone()),
                text: "Invalid combo with refs".into(),
                refs: vec!["src/lib.rs".into()],
            },
            at(1),
        )
        .err()
        .expect("--decision + --ref must refuse");
    assert!(ref_err.error.to_string().contains("--ref"));

    // Refused on restricted tasks.
    let restricted_err = cli
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(restricted_task.short_ref.clone()),
                text: "Should be refused on restricted task".into(),
                refs: vec![],
            },
            at(1),
        )
        .err()
        .expect("decision on restricted task must refuse");
    assert!(restricted_err.error.to_string().contains("restricted"));

    // Refused for path-shaped unshareable actor.
    let bad_actor = verbs_for(&db, &project, "/home/alice/dev", "bad-1", false);
    assert!(
        bad_actor
            .note(
                &NoteInput {
                    status: false,
                    decision: true,
                    work_ref: Some(open.short_ref.clone()),
                    text: "Should refuse path-shaped actor".into(),
                    refs: vec![],
                },
                at(1),
            )
            .is_err()
    );

    // Refused on completed tasks.
    cli.claim(
        crate::verbs::ClaimInput {
            work_ref: open.short_ref.clone(),
            ttl_seconds: None,
            recover: None,
        },
        at(2),
    )
    .unwrap();
    cli.done(
        DoneInput {
            work_ref: Some(open.short_ref.clone()),
            summary: Some("Done".into()),
            ..Default::default()
        },
        at(3),
    )
    .unwrap();
    let closed_err = cli
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(open.short_ref.clone()),
                text: "Decision on completed task must refuse".into(),
                refs: vec![],
            },
            at(4),
        )
        .err()
        .expect("decision on completed task must refuse");
    assert!(closed_err.error.to_string().contains("open work"));
}

#[test]
fn decision_lookup_distinguishes_syntax_unavailable_local_only_and_collisions_without_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-negatives".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let task_a = producer
        .create_work(
            &root_request(&project.0, "Task A", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let task_b = producer
        .create_work(
            &root_request(&project.0, "Task B", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(producer);

    let arch = verbs_for(&producer_db, &project, "architect/main", "arch-1", false);
    let secret_on_b = "Sensitive planning decision belonging ONLY to task B";
    let dec_b = arch
        .note(
            &NoteInput {
                status: false,
                decision: true,
                work_ref: Some(task_b.short_ref.clone()),
                text: secret_on_b.into(),
                refs: vec![],
            },
            at(1),
        )
        .unwrap();
    let dec_b_id = dec_b.value["evidence"].as_str().unwrap().to_owned();

    let producer = SqliteStore::open(&producer_db).unwrap();
    let exported = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported,
        false,
        None,
        "sync-neg",
        2,
    )
    .unwrap();
    drop(receiver);

    let coder_cli = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", false);

    // 1. Malformed syntax -> syntax error (not unavailability).
    let malformed = coder_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some("not-a-valid-hex-id".into()),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("malformed ref must refuse");
    assert!(
        malformed
            .error
            .to_string()
            .contains("use at least eight hex digits"),
        "expected syntax error, got: {}",
        malformed.error
    );

    // 2. Valid full ID that belongs to sibling Task B queried against Task A ->
    //    unavailable on Task A, ZERO leak of Task B's prose, suggests sync / --decision.
    let wrong_task = coder_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(dec_b_id.clone()),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("wrong task lookup must refuse");
    let wrong_task_msg = wrong_task.error.to_string();
    assert!(
        wrong_task_msg.contains("not available on this task on this host")
            && wrong_task_msg.contains("--decision"),
        "expected unavailability guidance, got: {wrong_task_msg}"
    );
    assert!(
        !wrong_task_msg.contains(secret_on_b),
        "refusal must never leak unrelated task's text"
    );
    let wrong_guidance = wrong_task.guidance();
    assert!(
        wrong_guidance.next.is_empty(),
        "unavailable full-ID lookup must not emit a --notes window command: {:?}",
        wrong_guidance.next
    );
    let wrong_rendered = crate::verbs::store_error_value(&wrong_task.error);
    let wrong_remedy = wrong_rendered["error"]["details"]["remedy"]
        .as_str()
        .unwrap();
    assert!(
        wrong_remedy.contains("task-sync sync")
            && wrong_remedy.contains("host where it was recorded")
            && !wrong_remedy.contains("printed beside the note"),
        "unexpected unavailable remedy: {wrong_remedy}"
    );

    // 3. Short 8-hex prefix of remote original decision ID -> refused (full ID only).
    let short_prefix = coder_cli
        .show_records(
            &task_b.short_ref,
            &ShowInput {
                note: Some(dec_b_id[..8].to_owned()),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("short prefix for remote original decision ID must refuse");
    assert!(
        short_prefix
            .error
            .to_string()
            .contains("full 32- or 64-character hex id"),
        "expected full-id guidance, got: {}",
        short_prefix.error
    );

    // 4. Known local-only history/event ID on THIS task -> explicitly distinguished.
    coder_cli
        .claim(
            crate::verbs::ClaimInput {
                work_ref: task_a.short_ref.clone(),
                ttl_seconds: None,
                recover: None,
            },
            at(3),
        )
        .unwrap();
    let history = coder_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                history: true,
                ..Default::default()
            },
            at(3),
        )
        .unwrap();
    let history_locator = history.value["history"]["items"][0]["locator"]
        .as_str()
        .unwrap()
        .split(':')
        .next()
        .unwrap()
        .to_owned();
    let local_only_err = coder_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(history_locator),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("local history id on --note must refuse");
    assert!(
        local_only_err
            .error
            .to_string()
            .contains("local-only history or execution record on this item"),
        "expected local-only distinction, got: {}",
        local_only_err.error
    );
    let local_guidance = local_only_err.guidance();
    assert_eq!(
        local_guidance.next,
        vec![format!("engram work show '{}' --history", task_a.short_ref)],
        "local-only history lookup must direct callers to --history, not --notes"
    );
    let local_rendered = crate::verbs::store_error_value(&local_only_err.error);
    let local_remedy = local_rendered["error"]["details"]["remedy"]
        .as_str()
        .unwrap();
    assert!(
        local_remedy.contains("show --history")
            && !local_remedy.contains("printed beside the note"),
        "unexpected local-history remedy: {local_remedy}"
    );

    // 4b. External-intake-only task (`WorkOrigin::Imported`, zero task-sync origin/baseline):
    //     both full-ID and short-ID misses must stay ordinary local invalid-reference refusals
    //     without suggesting task-sync sync or remote original IDs.
    let intake_ref = {
        let mut store = SqliteStore::open(&receiver_db).unwrap();
        let payload = CanonicalObject::freeze(&serde_json::json!({"external": "intake"})).unwrap();
        let intake = crate::domain::WorkImportInput {
            snapshot: crate::domain::WorkSourceSnapshot {
                schema_version: crate::domain::SCHEMA_VERSION,
                adapter_kind: "planner".into(),
                canonical_ref: "planner/external-1".into(),
                projected: crate::WorkSourceProjection {
                    title: Some("External intake task".into()),
                    body: Some("Imported outside Git task sync".into()),
                    status: Some("open".into()),
                    owner: None,
                },
                captured_at: at(3),
                source_revision: Some("1".into()),
                fingerprint: "planner-rev-1".into(),
                canonical_url: None,
                payload_hash: payload.key().clone(),
                raw: std::collections::BTreeMap::default(),
            },
            draft: Some(crate::domain::WorkImportDraft {
                title: "External intake task".into(),
                outcome: "Verify external intake never pretends to be task-synced".into(),
                acceptance: Vec::new(),
            }),
        };
        let preview = store.preview_work_import(&project, &intake, at(3)).unwrap();
        let applied = store
            .apply_work_import(
                &project,
                &intake,
                &preview.preview_token,
                &actor("importer/local"),
                at(3),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let intake_item = store.get_work_item(applied.work_id).unwrap();
        assert_eq!(intake_item.origin, crate::WorkOrigin::Imported);
        intake_item.short_ref
    };
    let intake_full_err = coder_cli
        .show_records(
            &intake_ref,
            &ShowInput {
                note: Some(dec_b_id.clone()),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("full-ID miss on external-intake-only task must refuse");
    let intake_full_msg = intake_full_err.error.to_string();
    assert!(
        intake_full_msg.contains("note locator does not belong to this item")
            && !intake_full_msg.contains("not available on this task on this host")
            && !intake_full_msg.contains("--decision"),
        "external-intake-only full-ID miss must not claim remote sync unavailability: {intake_full_msg}"
    );
    let intake_full_remedy =
        crate::verbs::store_error_value(&intake_full_err.error)["error"]["details"]["remedy"]
            .as_str()
            .unwrap()
            .to_owned();
    assert!(
        !intake_full_remedy.contains("task-sync sync"),
        "external-intake-only full-ID miss must not recommend task-sync sync: {intake_full_remedy}"
    );
    let intake_short_err = coder_cli
        .show_records(
            &intake_ref,
            &ShowInput {
                note: Some(dec_b_id[..8].to_owned()),
                ..Default::default()
            },
            at(3),
        )
        .err()
        .expect("short-ID miss on external-intake-only task must refuse");
    let intake_short_msg = intake_short_err.error.to_string();
    assert!(
        intake_short_msg.contains("note locator does not belong to this item")
            && !intake_short_msg.contains("full 32- or 64-character hex id"),
        "external-intake-only short-ID miss must not emit remote original-ID guidance: {intake_short_msg}"
    );

    // 5. Indexed lookup: resolving Task B's decision by full ID triggers ZERO full origin scans.
    let before_scans = crate::storage::work::task_sync::origin::ENUMERATIONS.with(|c| c.get());
    let ok = coder_cli
        .show_records(
            &task_b.short_ref,
            &ShowInput {
                note: Some(dec_b_id.clone()),
                ..Default::default()
            },
            at(3),
        )
        .unwrap();
    let after_scans = crate::storage::work::task_sync::origin::ENUMERATIONS.with(|c| c.get());
    assert_eq!(ok.value["note"]["summary"], secret_on_b);
    assert_eq!(
        before_scans, after_scans,
        "decision lookup must use indexed lookup, never a full origin scan"
    );

    // 6. Conflicting decision body for same ID -> refused (shared_identity), original kept.
    let mut tampered = exported.clone();
    tampered
        .tasks
        .iter_mut()
        .find(|t| t.id == task_b.work_id)
        .unwrap()
        .decisions[0]
        .body = "Tampered decision prose".into();
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    let tampered_result = apply_tree(
        &mut receiver,
        &project,
        &tampered,
        false,
        None,
        "sync-tampered",
        4,
    )
    .unwrap();
    let tampered_task = tampered_result
        .tasks
        .iter()
        .find(|row| row.task == task_b.work_id)
        .expect("task_b outcome");
    assert_ne!(
        tampered_task.status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "mutating a retained decision body under the same ID must not apply"
    );
    assert_eq!(tampered_task.reason.as_deref(), Some("shared_identity"));

    // 7. Dropping a retained decision on round trip -> refused (decision_removal), original kept.
    let mut dropped = exported.clone();
    dropped
        .tasks
        .iter_mut()
        .find(|t| t.id == task_b.work_id)
        .unwrap()
        .decisions
        .clear();
    let dropped_result = apply_tree(
        &mut receiver,
        &project,
        &dropped,
        false,
        None,
        "sync-dropped",
        5,
    )
    .unwrap();
    let dropped_task = dropped_result
        .tasks
        .iter()
        .find(|row| row.task == task_b.work_id)
        .expect("task_b drop outcome");
    assert_ne!(
        dropped_task.status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "dropping a retained decision on round trip must not apply"
    );
    assert_eq!(dropped_task.reason.as_deref(), Some("decision_removal"));

    // 8. Reusing a decision ID on another task -> refused (id_collision).
    let mut moved = exported;
    let moved_decision = moved
        .tasks
        .iter()
        .find(|t| t.id == task_b.work_id)
        .unwrap()
        .decisions[0]
        .clone();
    moved
        .tasks
        .iter_mut()
        .find(|t| t.id == task_a.work_id)
        .unwrap()
        .decisions
        .push(moved_decision);
    assert!(
        moved.validate().is_err(),
        "duplicate decision ID across tasks must fail tree validation"
    );
    moved
        .tasks
        .iter_mut()
        .find(|t| t.id == task_b.work_id)
        .unwrap()
        .decisions
        .clear();
    let moved_result = apply_tree(
        &mut receiver,
        &project,
        &moved,
        false,
        None,
        "sync-moved",
        6,
    )
    .unwrap();
    let moved_a = moved_result
        .tasks
        .iter()
        .find(|row| row.task == task_a.work_id)
        .expect("task_a move outcome");
    assert_ne!(
        moved_a.status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "reusing an existing decision ID on another task must not apply"
    );
    assert_eq!(moved_a.reason.as_deref(), Some("id_collision"));
    drop(receiver);

    // Original decision on Task B remains completely intact and readable.
    let still_ok = coder_cli
        .show_records(
            &task_b.short_ref,
            &ShowInput {
                note: Some(dec_b_id),
                ..Default::default()
            },
            at(7),
        )
        .unwrap();
    assert_eq!(still_ok.value["note"]["summary"], secret_on_b);
}

fn record_decision(
    store: &mut SqliteStore,
    project: &ProjectId,
    work_id: crate::WorkId,
    body: &str,
    actor_name: &str,
    key: &str,
    minute: i64,
) -> ObjectId {
    let item = store.get_work_item(work_id).unwrap();
    store
        .record_work_planning_decision(
            &crate::domain::RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: item.revision,
                session_id: SessionId(actor_name.into()),
                body: body.into(),
                actor: actor(actor_name),
                idempotency_key: key.into(),
                recorded_at: at(minute),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence
}

fn record_observation(
    store: &mut SqliteStore,
    project: &ProjectId,
    work_id: crate::WorkId,
    summary: &str,
    key: &str,
    minute: i64,
) -> ObjectId {
    let item = store.get_work_item(work_id).unwrap();
    store
        .record_work_observation(
            &RecordWorkObservationRequest {
                status: false,
                project_id: project.clone(),
                work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("observer".into()),
                summary: summary.into(),
                refs: Vec::new(),
                actor: crate::domain::non_holder_note_actor(actor("observer")),
                idempotency_key: key.into(),
                recorded_at: at(minute),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence
}

#[test]
fn native_evidence_capture_and_retention_withhold_planning_decisions_without_bodies() {
    use crate::storage::{NativeEvidenceCaptureRequest, NativeEvidenceFeed};
    use crate::task_sync::origin::EnrollRequest;
    use crate::{DevelopmentNoopRedactor, FeedId};

    let _home = crate::test_support::temp_home().unwrap();
    let project = ProjectId("decision-native-capture".into());
    let db = crate::project_database_path(_home.path(), &project);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let item = store
        .create_work(
            &root_request(&project.0, "Evidence capture with planning decision", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held =
        crate::storage::work::test_support::claim(&mut store, &item, "runner", "claim", 2, 600);
    let item = store.get_work_item(item.work_id).unwrap();
    let evidence_id = store
        .record_work_evidence(
            &crate::RecordWorkEvidenceRequest {
                work_id: item.work_id,
                run_id: held.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Shared native finding".into(),
                refs: Vec::new(),
                actor: actor("runner"),
                idempotency_key: "native-check".into(),
                recorded_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let decision_sentinel = "DECISION_BODY_MUST_STAY_OUT_OF_EVIDENCE_PACKS";
    let decision_id = record_decision(
        &mut store,
        &project,
        item.work_id,
        decision_sentinel,
        "architect/main",
        "decision-before-capture",
        4,
    );

    // Planning decisions live ONLY on dedicated planning-decision feeds, never
    // on the project evidence feed or root_work execution feed.
    let project_entries: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries
             WHERE feed_kind = 'project' AND object_id = ?1",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let root_entries: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries
             WHERE feed_kind = 'root_work' AND object_id = ?1",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let dedicated_project_entries: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries
             WHERE feed_kind = 'project_planning_decisions' AND object_id = ?1 AND object_kind = 'work_planning_decision'",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let dedicated_item_entries: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries
             WHERE feed_kind = 'work_planning_decision' AND object_id = ?1 AND object_kind = 'work_planning_decision'",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(project_entries, 0);
    assert_eq!(root_entries, 0);
    assert_eq!(dedicated_project_entries, 1);
    assert_eq!(dedicated_item_entries, 1);

    let origin = store
        .enroll_task_sync_origin(
            &project,
            &actor("collector"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(5),
        )
        .unwrap();
    let project_cut: i64 = store
        .connection
        .query_row(
            "SELECT MAX(position) FROM work_feed_entries WHERE feed_kind = 'project' AND feed_id = ?1",
            [project.0.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let root_cut: i64 = store
        .connection
        .query_row(
            "SELECT MAX(position) FROM work_feed_entries WHERE feed_kind = 'root_work' AND feed_id = ?1",
            [item.root_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let run_cut =
        crate::storage::work::feeds::current_run_feed_cut_on(&store.connection, held.run_id)
            .unwrap()
            .position;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("native-test".into()),
    };
    let request = NativeEvidenceCaptureRequest {
        capture: ObjectId::mint(),
        origin: origin.origin_id,
        profile: profile.clone(),
        roots: vec![evidence_id],
        feeds: vec![
            NativeEvidenceFeed {
                feed: FeedId::Project(project.clone()),
                through: project_cut,
            },
            NativeEvidenceFeed {
                feed: FeedId::RootWork(item.root_id),
                through: root_cut,
            },
            NativeEvidenceFeed {
                feed: FeedId::RunExecution(held.run_id),
                through: run_cut,
            },
        ],
        maximum_pack_records: 8,
    };
    let captured = store
        .capture_native_evidence(
            &project,
            &SessionId("collector".into()),
            &actor("collector"),
            &request,
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let page = store
        .export_native_evidence_capture(&project, &captured.cursor, 32, &profile)
        .unwrap();
    assert_eq!(page.next, None);

    // Zero decision bodies, zero decision IDs, and zero planning-decision kinds anywhere in any evidence pack!
    for pack in &page.packs {
        let pack_bytes = pack.to_bytes().unwrap();
        let serialized = String::from_utf8_lossy(&pack_bytes);
        assert!(
            !serialized.contains(decision_sentinel),
            "evidence pack must never carry planning decision bodies"
        );
        assert!(
            !serialized.contains(decision_id.as_str()),
            "evidence pack must never carry planning decision identities"
        );
        assert!(
            !serialized.contains("work_planning_decision"),
            "evidence pack must never mention work_planning_decision"
        );
    }

    // Receiver retains the pack cleanly with zero decision rows in evidence feed members,
    // and both stores pass full integrity verification.
    let mut destination = SqliteStore::open_in_memory().unwrap();
    let admissions = page
        .packs
        .iter()
        .map(|_| ObjectId::mint())
        .collect::<Vec<_>>();
    destination
        .retain_evidence_batch(
            &project,
            &page.packs.iter().zip(&admissions).collect::<Vec<_>>(),
        )
        .unwrap();
    let retained_decision_feed_rows: i64 = destination
        .connection
        .query_row(
            "SELECT count(*) FROM work_task_sync_evidence_feed_members WHERE object_id = ?1",
            [decision_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained_decision_feed_rows, 0);
    assert!(store.verify_all().unwrap().is_healthy());
    assert!(destination.verify_all().unwrap().is_healthy());
}

#[test]
fn inline_sync_hold_strips_decision_bodies_and_restricted_tasks_omit_decisions() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};
    use crate::task_sync::folder_resolution::TaskTextOverlap;
    use crate::task_sync::notes::NoteOmissions;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let project = ProjectId("decision-inline-hold".into());
    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(&project.0, "Original governing title", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let decision_sentinel = "DECISION_PROSE_MUST_NOT_APPEAR_INLINE";
    let _dec_id = record_decision(
        &mut store,
        &project,
        work.work_id,
        decision_sentinel,
        "architect/main",
        "dec-inline",
        1,
    );
    let base_doc = store.export_task_tree(&project).unwrap().tasks.remove(0);
    assert_eq!(base_doc.decisions.len(), 1);

    let mut local_doc = base_doc.clone();
    local_doc.title = "Local edited governing title".into();
    let mut incoming_doc = base_doc.clone();
    incoming_doc.title = "Incoming edited governing title".into();

    let overlap = TaskTextOverlap {
        task: work.work_id,
        incoming_commit: "a".repeat(40),
        base: Some(base_doc),
        local: Some(local_doc),
        incoming: Some(incoming_doc),
    };
    let inline_detail = overlap.clone().active_run_detail(None).unwrap();
    assert!(
        inline_detail.contains("task_text_overlaps=")
            && inline_detail.contains("\"operands_omitted\":\"metadata_only\""),
        "active-run hold must emit metadata-only task_text_overlaps inline: {inline_detail}"
    );
    assert!(
        !inline_detail.contains(decision_sentinel)
            && !inline_detail.contains("Local edited governing title")
            && !inline_detail.contains("Incoming edited governing title"),
        "inline active-run hold output must never expand decision bodies or task titles: {inline_detail}"
    );
    assert!(
        inline_detail.contains("--comparison-dir"),
        "inline active-run hold should direct caller to --comparison-dir: {inline_detail}"
    );

    // Explicit `--comparison-dir` keeps exact operands including decision body and both titles.
    let comp_dir = dir.path().join("active-run-comparisons");
    let mut comparison_output =
        crate::task_sync::folder_resolution::TaskComparisonOutput::new(comp_dir.clone());
    let file_detail = overlap
        .clone()
        .active_run_detail(Some(&mut comparison_output))
        .unwrap();
    assert!(file_detail.is_empty(), "{file_detail}");
    comparison_output.write().unwrap();
    let local_written = std::fs::read_to_string(
        comp_dir
            .join("a".repeat(40))
            .join("local")
            .join(format!("{}.json", work.work_id.0)),
    )
    .unwrap();
    let incoming_written = std::fs::read_to_string(
        comp_dir
            .join("a".repeat(40))
            .join("incoming")
            .join(format!("{}.json", work.work_id.0)),
    )
    .unwrap();
    assert!(
        local_written.contains(decision_sentinel)
            && local_written.contains("Local edited governing title"),
        "explicit --comparison-dir must preserve exact local decision and title: {local_written}"
    );
    assert!(
        incoming_written.contains(decision_sentinel)
            && incoming_written.contains("Incoming edited governing title"),
        "explicit --comparison-dir must preserve exact incoming decision and title: {incoming_written}"
    );

    // Oversized (>2 MiB) operand still emits the metadata-only inline row without
    // serializing operands, while `--comparison-dir` still enforces the 2 MiB limit.
    let mut oversized = overlap;
    oversized.local.as_mut().unwrap().outcome = "X".repeat(2 * 1024 * 1024 + 64);
    let oversized_inline = oversized.clone().active_run_detail(None).unwrap();
    assert!(
        oversized_inline.contains("task_text_overlaps=")
            && oversized_inline.contains("\"operands_omitted\":\"metadata_only\"")
            && !oversized_inline.contains("exceeds its output limit"),
        "oversized active-run overlap must preserve inline metadata row: {oversized_inline}"
    );
    let mut oversized_comp_out = crate::task_sync::folder_resolution::TaskComparisonOutput::new(
        dir.path().join("oversized-active-run"),
    );
    let oversized_file_detail = oversized
        .active_run_detail(Some(&mut oversized_comp_out))
        .unwrap();
    assert!(
        oversized_file_detail.contains("exceeds its output limit"),
        "explicit --comparison-dir must still enforce the 2 MiB operand limit: {oversized_file_detail}"
    );

    // Restricting the task must suppress decision capture even in comparison mode.
    let item = store.get_work_item(work.work_id).unwrap();
    store
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into()]),
                    ..Default::default()
                },
                actor: actor("architect/main"),
                idempotency_key: "restrict-task".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let restricted_item = store.get_work_item(work.work_id).unwrap();
    let mut omissions = NoteOmissions::default();
    let mut activity_omissions = NoteOmissions::default();
    let (comparison_doc, _) = crate::storage::work::task_sync::capture::capture_document_on(
        &store.connection,
        restricted_item,
        false,
        None,
        true,
        &mut omissions,
        &mut activity_omissions,
    )
    .unwrap();
    assert!(
        comparison_doc.decisions.is_empty(),
        "restricted task must never capture decisions even in comparison mode"
    );
}

#[test]
fn restrict_and_unrestrict_round_trip_retains_late_admitted_decision() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-restrict-roundtrip".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task undergoing restrict round trip", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_tree = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        None,
        "sync-1",
        1,
    )
    .unwrap();
    drop(receiver);

    // Producer adds a late decision and exports to receiver with notes off.
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let late_body = "Late architectural decision that must survive restrict/unrestrict";
    let late_id = record_decision(
        &mut producer,
        &project,
        work.work_id,
        late_body,
        "architect/main",
        "late-dec-restrict",
        2,
    );
    let with_late = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &with_late,
        false,
        None,
        "sync-2",
        3,
    )
    .unwrap();

    // Receiver temporarily labels the task `restricted`, exports (omitted), then unrestricts.
    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: recv_item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into()]),
                    ..Default::default()
                },
                actor: actor("coder/linux"),
                idempotency_key: "restrict-recv".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let restricted_export = receiver.export_task_tree(&project).unwrap();
    assert_eq!(restricted_export.tasks.len(), 1);
    assert!(
        restricted_export.tasks[0].decisions.is_empty(),
        "restricted task export must withhold decisions"
    );
    // Sync the restricted state through a peer round-trip, then unrestrict.
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    apply_tree(
        &mut producer,
        &project,
        &restricted_export,
        false,
        None,
        "sync-restricted",
        4,
    )
    .unwrap();
    let prod_restricted = producer.export_task_tree(&project).unwrap();
    drop(producer);
    apply_tree(
        &mut receiver,
        &project,
        &prod_restricted,
        false,
        None,
        "sync-restricted-back",
        4,
    )
    .unwrap();

    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: recv_item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(Vec::new()),
                    ..Default::default()
                },
                actor: actor("coder/linux"),
                idempotency_key: "unrestrict-recv".into(),
                updated_at: at(5),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let unrestricted_export = receiver.export_task_tree(&project).unwrap();
    assert_eq!(unrestricted_export.tasks.len(), 1);
    assert_eq!(unrestricted_export.tasks[0].decisions.len(), 1);
    assert_eq!(unrestricted_export.tasks[0].decisions[0].id, late_id);
    assert_eq!(unrestricted_export.tasks[0].decisions[0].body, late_body);
    drop(receiver);

    // Round-tripping back to producer must succeed cleanly without decision_removal refusal.
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let back = apply_tree(
        &mut producer,
        &project,
        &unrestricted_export,
        false,
        None,
        "sync-back",
        6,
    )
    .unwrap();
    let row = back
        .tasks
        .iter()
        .find(|row| row.task == work.work_id)
        .unwrap();
    assert_eq!(row.status, crate::storage::TaskSyncTaskStatus::Applied);
}

#[test]
fn keyed_full_id_lookup_avoids_note_index_scans_and_foreign_decision_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-keyed-cost".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let task_a = producer
        .create_work(
            &root_request(&project.0, "Task A with many notes", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let task_b = producer
        .create_work(
            &root_request(&project.0, "Task B with foreign decision", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    // Seed 15 ordinary notes on Task A.
    let mut last_ordinary_note = String::new();
    for idx in 0..15 {
        let obs = record_observation(
            &mut producer,
            &project,
            task_a.work_id,
            &format!("Ordinary observation #{idx}"),
            &format!("obs-{idx}"),
            1 + idx,
        );
        last_ordinary_note = obs.to_string();
    }
    let dec_a = record_decision(
        &mut producer,
        &project,
        task_a.work_id,
        "Task A native decision",
        "architect/main",
        "dec-a",
        20,
    );
    let dec_b = record_decision(
        &mut producer,
        &project,
        task_b.work_id,
        "Task B foreign decision body",
        "architect/main",
        "dec-b",
        21,
    );
    let exported = producer.export_task_tree(&project).unwrap();
    drop(producer);

    let prod_cli = verbs_for(&producer_db, &project, "architect/main", "arch-1", false);

    // 1. Native hit on Task A -> 0 note_index_visits.
    crate::storage::work::cost::start();
    let hit = prod_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(dec_a.to_string()),
                ..Default::default()
            },
            at(22),
        )
        .unwrap();
    let hit_cost = crate::storage::work::cost::finish();
    assert_eq!(hit.value["note"]["summary"], "Task A native decision");
    assert_eq!(hit_cost["total"]["note_index_visits"], 0);

    // 2. Foreign decision ID queried on Task A -> 0 note_index_visits AND 0 decision decodes!
    crate::storage::work::cost::start();
    let foreign_err = prod_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(dec_b.to_string()),
                ..Default::default()
            },
            at(22),
        )
        .err()
        .expect("foreign decision must refuse on wrong task");
    let foreign_cost = crate::storage::work::cost::finish();
    assert!(
        !foreign_err
            .error
            .to_string()
            .contains("Task B foreign decision body")
    );
    assert_eq!(foreign_cost["total"]["note_index_visits"], 0);
    assert!(
        foreign_cost["total"]["typed_work_object_decodes"]
            .get("work_planning_decision")
            .is_none(),
        "foreign task decision body must never be decoded: {foreign_cost}"
    );

    // 3. Ordinary full-ID note on Task A STILL resolves with 0 note_index_visits!
    crate::storage::work::cost::start();
    let ordinary = prod_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(last_ordinary_note),
                ..Default::default()
            },
            at(22),
        )
        .unwrap();
    let ordinary_cost = crate::storage::work::cost::finish();
    assert_eq!(
        ordinary.value["note"]["summary"],
        "Ordinary observation #14"
    );
    assert_eq!(ordinary_cost["total"]["note_index_visits"], 0);

    // 4. Receiver lookup on multi-task import -> 0 note_index_visits & 0 import_planning decodes.
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported,
        false,
        None,
        "sync-cost",
        23,
    )
    .unwrap();
    drop(receiver);
    let recv_cli = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", false);
    crate::storage::work::cost::start();
    let recv_hit = recv_cli
        .show_records(
            &task_a.short_ref,
            &ShowInput {
                note: Some(dec_a.to_string()),
                ..Default::default()
            },
            at(24),
        )
        .unwrap();
    let recv_cost = crate::storage::work::cost::finish();
    assert_eq!(recv_hit.value["note"]["summary"], "Task A native decision");
    assert_eq!(recv_cost["total"]["note_index_visits"], 0);
    assert!(
        recv_cost["total"]["typed_work_object_decodes"]
            .get("task_sync_import_planning")
            .is_none(),
        "shared decision lookup must not decode whole multi-task import planning objects: {recv_cost}"
    );
}

#[test]
fn interrupted_publication_recovery_tracks_unadmitted_native_decisions_with_notes_off() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-recovery-notes-off".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task with native decision and ordinary note", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let ordinary_note = record_observation(
        &mut producer,
        &project,
        work.work_id,
        "Local ordinary observation",
        "obs-rec",
        1,
    );
    let decision_id = record_decision(
        &mut producer,
        &project,
        work.work_id,
        "Native decision that recovery must protect even with notes off",
        "architect/main",
        "dec-rec",
        2,
    );

    // With include_notes = false, unadmitted native members MUST still include the decision,
    // while keeping ordinary notes excluded.
    let unadmitted_off = producer
        .task_sync_local_unadmitted_native_members(&project, work.work_id, false)
        .unwrap();
    assert!(
        unadmitted_off.contains(&decision_id),
        "unadmitted native decisions must be tracked even when include_notes is false"
    );
    assert!(
        !unadmitted_off.contains(&ordinary_note),
        "ordinary notes must not be flagged when include_notes is false"
    );
    let candidate_check = producer
        .task_sync_unadmitted_native_decisions(
            &project,
            work.work_id,
            &std::collections::BTreeSet::from([decision_id.clone()]),
        )
        .unwrap();
    assert_eq!(candidate_check, vec![decision_id.clone()]);

    // Once imported on receiver with notes_included = false, the decision is admitted.
    let exported = producer.export_task_tree(&project).unwrap();
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported,
        false,
        None,
        "sync-rec",
        3,
    )
    .unwrap();
    assert!(
        receiver
            .task_sync_note_was_admitted(&project, work.work_id, &decision_id)
            .unwrap(),
        "imported decision must register as admitted for recovery checks"
    );
}

#[test]
fn bounded_decision_lookup_and_capture_stay_constant_across_revisions_and_legacy_32_hex_prefix() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-bounded-revisions".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task with imported notes and many revisions", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let task_b = producer
        .create_work(
            &root_request(
                &project.0,
                "Sibling task with late decision and many revisions",
                0,
            ),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut origin_note_id = ObjectId::mint();
    for idx in 0..10 {
        let obs = record_observation(
            &mut producer,
            &project,
            work.work_id,
            &format!("Initial imported note #{idx}"),
            &format!("init-note-{idx}"),
            1 + idx,
        );
        if idx == 0 {
            origin_note_id = obs;
        }
    }
    let initial_tree = producer
        .export_task_tree_with_notes(&project, "producer-box")
        .unwrap()
        .tree;

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        true,
        Some("receiver-box"),
        "sync-init",
        14,
    )
    .unwrap();

    // Add both a late-admitted ordinary note and a late-admitted decision on
    // both `work` and sibling `task_b` so all repeat across every subsequent
    // planning revision on receiver.
    let late_note_id = record_observation(
        &mut producer,
        &project,
        work.work_id,
        "Late ordinary note repeated across revisions",
        "late-note-0",
        15,
    );
    let late_dec_id = record_decision(
        &mut producer,
        &project,
        work.work_id,
        "Immutable late decision repeated across revisions",
        "architect/main",
        "dec-rev-0",
        16,
    );
    let task_b_late_note_id = record_observation(
        &mut producer,
        &project,
        task_b.work_id,
        "Task B late ordinary note repeated across revisions",
        "task-b-late-note-0",
        16,
    );
    let task_b_late_dec_sentinel = "TASK_B_FOREIGN_LATE_DECISION_SENTINEL";
    let task_b_late_dec_id = record_decision(
        &mut producer,
        &project,
        task_b.work_id,
        task_b_late_dec_sentinel,
        "architect/main",
        "task-b-dec-rev-0",
        16,
    );
    let with_late = producer
        .export_task_tree_with_notes(&project, "producer-box")
        .unwrap()
        .tree;
    apply_tree(
        &mut receiver,
        &project,
        &with_late,
        true,
        Some("receiver-box"),
        "sync-late",
        17,
    )
    .unwrap();
    drop(receiver);

    let recv_cli = verbs_for(&receiver_db, &project, "coder/linux", "coder-1", false);

    let sql_vm_steps = |snap: &serde_json::Value, label: &str| -> u64 {
        snap["total"]["sql"]
            .get(label)
            .and_then(|entry| entry.get("vm_steps"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };

    let measure_production_costs = |minute: i64| {
        // 1. Late decision hit (production show_records -> lookup_initial_origin_note + lookup_shared_decision).
        crate::storage::work::cost::start();
        let dec_hit = recv_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(late_dec_id.to_string()),
                    ..Default::default()
                },
                at(minute),
            )
            .unwrap();
        let dec_cost = crate::storage::work::cost::finish();
        assert_eq!(
            dec_hit.value["note"]["summary"],
            "Immutable late decision repeated across revisions"
        );
        assert_eq!(dec_cost["total"]["note_index_visits"], 0);

        // 2. Late ordinary note hit (must NOT walk planning revisions in lookup_shared_decision!).
        crate::storage::work::cost::start();
        let late_note_hit = recv_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(late_note_id.to_string()),
                    ..Default::default()
                },
                at(minute),
            )
            .unwrap();
        let late_note_cost = crate::storage::work::cost::finish();
        assert_eq!(
            late_note_hit.value["note"]["summary"],
            "Late ordinary note repeated across revisions"
        );
        assert_eq!(late_note_cost["total"]["note_index_visits"], 0);
        assert!(
            sql_vm_steps(&late_note_cost, "admitted_decision_pk") <= 40,
            "admitted ordinary note lookup must take at most one PK miss: {late_note_cost}"
        );

        // 3. Initial origin note hit (must NOT walk planning revisions in lookup_shared_decision!).
        crate::storage::work::cost::start();
        let orig_note_hit = recv_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(origin_note_id.to_string()),
                    ..Default::default()
                },
                at(minute),
            )
            .unwrap();
        let orig_note_cost = crate::storage::work::cost::finish();
        assert_eq!(
            orig_note_hit.value["note"]["summary"],
            "Initial imported note #0"
        );
        assert_eq!(orig_note_cost["total"]["note_index_visits"], 0);

        // 4. Wrong-task lookup of sibling Task B's late decision (must stay O(1) via PK miss
        //    without walking Task B's planning revisions or leaking Task B's body!).
        crate::storage::work::cost::start();
        let wrong_task_dec_err = recv_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(task_b_late_dec_id.to_string()),
                    ..Default::default()
                },
                at(minute),
            )
            .err()
            .expect("wrong-task late decision ID must refuse");
        let wrong_task_dec_cost = crate::storage::work::cost::finish();
        assert!(
            wrong_task_dec_err
                .error
                .to_string()
                .contains("not available on this task on this host")
        );
        assert!(
            !wrong_task_dec_err
                .error
                .to_string()
                .contains(task_b_late_dec_sentinel),
            "wrong-task lookup must never leak sibling decision body"
        );
        assert_eq!(wrong_task_dec_cost["total"]["note_index_visits"], 0);

        // 5. Wrong-task lookup of sibling Task B's late ordinary note must also stay O(1).
        crate::storage::work::cost::start();
        let wrong_task_note_err = recv_cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(task_b_late_note_id.to_string()),
                    ..Default::default()
                },
                at(minute),
            )
            .err()
            .expect("wrong-task ordinary note ID must refuse");
        let wrong_task_note_cost = crate::storage::work::cost::finish();
        assert!(
            wrong_task_note_err
                .error
                .to_string()
                .contains("not available on this task on this host")
        );
        assert_eq!(wrong_task_note_cost["total"]["note_index_visits"], 0);

        // 6. Production capture (`export_task_tree_with_notes`) measures admitted_decisions_scan & native_decision_ids_for_item.
        let recv_store = SqliteStore::open(&receiver_db).unwrap();
        crate::storage::work::cost::start();
        let reexport = recv_store
            .export_task_tree_with_notes(&project, "receiver-box")
            .unwrap();
        let capture_cost = crate::storage::work::cost::finish();
        assert_eq!(
            reexport
                .tree
                .tasks
                .iter()
                .find(|task| task.id == work.work_id)
                .unwrap()
                .decisions
                .len(),
            1
        );
        (
            sql_vm_steps(&dec_cost, "lookup_initial_origin_note_probe"),
            sql_vm_steps(&dec_cost, "admitted_decision_pk"),
            sql_vm_steps(&late_note_cost, "lookup_initial_origin_note_probe"),
            sql_vm_steps(&wrong_task_dec_cost, "admitted_decision_pk"),
            sql_vm_steps(&capture_cost, "admitted_decisions_scan"),
            sql_vm_steps(&capture_cost, "native_decision_ids_for_item"),
            sql_vm_steps(&dec_cost, "lookup_full_id_native_notes"),
            sql_vm_steps(&dec_cost, "lookup_full_id_restored_records"),
            sql_vm_steps(&dec_cost, "lookup_full_id_planning_records"),
            sql_vm_steps(&wrong_task_dec_cost, "lookup_full_id_history_restored"),
        )
    };

    let apply_revisions = |producer: &mut SqliteStore, range: std::ops::RangeInclusive<i64>| {
        let mut receiver = SqliteStore::open(&receiver_db).unwrap();
        for rev in range {
            // Also seed local observations on receiver so observation-index scans would show up.
            record_observation(
                &mut receiver,
                &project,
                work.work_id,
                &format!("Receiver local observation #{rev}"),
                &format!("recv-obs-{rev}"),
                20 + rev,
            );
            for target_id in [work.work_id, task_b.work_id] {
                let p_item = producer.get_work_item(target_id).unwrap();
                producer
                    .revise_work(
                        &ReviseWorkRequest {
                            work_id: target_id,
                            expected_revision: p_item.revision,
                            authority: WorkPlanningAuthority::Project,
                            patch: WorkRevisionPatch {
                                title: Some(format!("Revision title #{rev} for {}", target_id.0)),
                                ..Default::default()
                            },
                            actor: actor("architect/main"),
                            idempotency_key: format!("rev-{rev}-{}", target_id.0),
                            updated_at: at(20 + rev),
                        },
                        &crate::DevelopmentNoopRedactor,
                    )
                    .unwrap();
            }
            let tree = producer
                .export_task_tree_with_notes(&project, "producer-box")
                .unwrap()
                .tree;
            apply_tree(
                &mut receiver,
                &project,
                &tree,
                true,
                Some("receiver-box"),
                &format!("sync-rev-{rev}"),
                20 + rev,
            )
            .unwrap();
        }
    };

    apply_revisions(&mut producer, 1..=2);
    let (
        orig_probe_2,
        dec_pk_2,
        late_orig_probe_2,
        wrong_task_dec_2,
        retain_2,
        native_2,
        local_notes_2,
        restored_2,
        planning_2,
        hist_restored_2,
    ) = measure_production_costs(45);
    assert!(
        dec_pk_2 > 0
            && wrong_task_dec_2 > 0
            && retain_2 > 0
            && native_2 > 0
            && local_notes_2 > 0
            && restored_2 > 0
            && planning_2 > 0
            && hist_restored_2 > 0
    );

    apply_revisions(&mut producer, 3..=15);
    let (
        orig_probe_15,
        dec_pk_15,
        late_orig_probe_15,
        wrong_task_dec_15,
        retain_15,
        native_15,
        local_notes_15,
        restored_15,
        planning_15,
        hist_restored_15,
    ) = measure_production_costs(46);

    assert!(
        orig_probe_15 <= orig_probe_2 + 25,
        "lookup_initial_origin_note_probe on decision hit must stay O(1) across 2 ({orig_probe_2}) vs 15 ({orig_probe_15}) revisions"
    );
    assert!(
        dec_pk_15 <= dec_pk_2 + 25,
        "admitted_decision_pk must stay O(1) across 2 ({dec_pk_2}) vs 15 ({dec_pk_15}) revisions"
    );
    assert!(
        late_orig_probe_15 <= late_orig_probe_2 + 25,
        "lookup_initial_origin_note_probe on late note hit must stay O(1) across 2 ({late_orig_probe_2}) vs 15 ({late_orig_probe_15}) revisions"
    );
    assert!(
        wrong_task_dec_15 <= wrong_task_dec_2 + 25,
        "wrong-task admitted_decision_pk must stay O(1) across 2 ({wrong_task_dec_2}) vs 15 ({wrong_task_dec_15}) revisions of sibling task"
    );
    assert!(
        retain_15 <= retain_2 + 50,
        "admitted_decisions_scan must stay O(1) across 2 ({retain_2}) vs 15 ({retain_15}) revisions"
    );
    assert!(
        native_15 <= native_2 + 25,
        "native_decision_ids_for_item must stay O(1) across 2 ({native_2}) vs 15 ({native_15}) revisions"
    );
    assert!(
        local_notes_15 <= local_notes_2 + 40,
        "lookup_full_id_native_notes must use record-ID PK seeks across 2 ({local_notes_2}) vs 15 ({local_notes_15}) observations"
    );
    assert!(
        restored_15 <= restored_2 + 25,
        "lookup_full_id_restored_records must use UNIQUE(record_id) seek across 2 ({restored_2}) vs 15 ({restored_15}) revisions"
    );
    assert!(
        planning_15 <= planning_2 + 40,
        "lookup_full_id_planning_records must use UNIQUE(feed_kind, feed_id, object_id) seek across 2 ({planning_2}) vs 15 ({planning_15}) revisions"
    );
    assert!(
        hist_restored_15 <= hist_restored_2 + 25,
        "lookup_full_id_history_restored must use UNIQUE(record_id) seek across 2 ({hist_restored_2}) vs 15 ({hist_restored_15}) revisions"
    );

    // 7. Title-only admission on a task with a retained decision across 15 prior revisions
    //    must perform ZERO full-document witness decodes (`validate_identities` O(1) fast path!).
    let p_item = producer.get_work_item(work.work_id).unwrap();
    producer
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: p_item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    title: Some("Title-only edit after 15 revisions".into()),
                    ..Default::default()
                },
                actor: actor("architect/main"),
                idempotency_key: "rev-16-title-only".into(),
                updated_at: at(47),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let title_only_tree = producer
        .export_task_tree_with_notes(&project, "producer-box")
        .unwrap()
        .tree;
    let work_doc_only = title_only_tree
        .tasks
        .iter()
        .find(|t| t.id == work.work_id)
        .unwrap()
        .clone();
    let mut decisions_only_doc = work_doc_only;
    decisions_only_doc.notes.clear();
    let recv_check = SqliteStore::open(&receiver_db).unwrap();
    crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES.with(|c| c.set(0));
    crate::storage::work::task_sync::shared::validate_identities(
        &recv_check.connection,
        &decisions_only_doc,
        &project,
    )
    .unwrap();
    let decision_witness_decodes =
        crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES.with(|c| c.get());
    assert_eq!(
        decision_witness_decodes, 0,
        "validate_identities must verify already-admitted decisions in O(1) without decoding historical TaskDocuments"
    );
    assert!(recv_check.verify_all().unwrap().is_healthy());
    drop(recv_check);
    drop(producer);

    // Full-ID miss on receiver with an imported note catalog must NOT decode task_sync_import_origin!
    let unknown_id = ObjectId::mint();
    crate::storage::work::cost::start();
    let miss_err = recv_cli
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(unknown_id.to_string()),
                ..Default::default()
            },
            at(50),
        )
        .err()
        .expect("unknown id must refuse");
    let miss_cost = crate::storage::work::cost::finish();
    assert!(
        miss_err
            .error
            .to_string()
            .contains("not available on this task on this host")
    );
    assert_eq!(miss_cost["total"]["note_index_visits"], 0);
    assert!(
        miss_cost["total"]["typed_work_object_decodes"]
            .get("task_sync_import_origin")
            .is_none(),
        "full-ID miss must not decode ImportOrigin: {miss_cost}"
    );

    // Legacy 64-hex local note ID queried by its 32-hex prefix MUST still resolve cleanly!
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    let obs_id = record_observation(
        &mut receiver,
        &project,
        work.work_id,
        "Legacy 64-hex observation target",
        "legacy-64-obs",
        51,
    );
    let legacy_64 = format!("{}{}", obs_id.as_str(), "a".repeat(32));
    assert_eq!(legacy_64.len(), 64);
    receiver
        .connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .unwrap();
    for sql in [
        "UPDATE objects SET object_id = ?1 WHERE object_id = ?2",
        "UPDATE work_observations SET observation_id = ?1 WHERE observation_id = ?2",
        "UPDATE work_feed_entries SET object_id = ?1 WHERE object_id = ?2",
    ] {
        receiver
            .connection
            .execute(sql, rusqlite::params![legacy_64, obs_id.as_str()])
            .unwrap();
    }
    receiver
        .connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .unwrap();
    drop(receiver);

    crate::storage::work::cost::start();
    let legacy_hit = recv_cli
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(legacy_64[..32].to_owned()),
                ..Default::default()
            },
            at(52),
        )
        .unwrap();
    let legacy_cost = crate::storage::work::cost::finish();
    assert_eq!(
        legacy_hit.value["note"]["summary"],
        "Legacy 64-hex observation target"
    );
    assert_eq!(legacy_cost["total"]["note_index_visits"], 0);
}

#[test]
fn native_ordinary_note_echo_remains_unambiguous_at_full_id() {
    let dir = tempfile::tempdir().unwrap();
    let host_a_db = dir.path().join("host_a.db");
    let host_b_db = dir.path().join("host_b.db");
    let project = ProjectId("native-echo-full-id".into());

    let mut host_a = SqliteStore::open(&host_a_db).unwrap();
    let work = host_a
        .create_work(
            &root_request(&project.0, "Task with native note echoed back", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let native_note_id = record_observation(
        &mut host_a,
        &project,
        work.work_id,
        "Native note authored on host A",
        "native-a-1",
        1,
    );
    let export_a = host_a
        .export_task_tree_with_notes(&project, "host-a")
        .unwrap()
        .tree;

    let mut host_b = SqliteStore::open(&host_b_db).unwrap();
    apply_tree(
        &mut host_b,
        &project,
        &export_a,
        true,
        Some("host-b"),
        "sync-a-to-b",
        2,
    )
    .unwrap();
    let item_b = host_b.get_work_item(work.work_id).unwrap();
    host_b
        .revise_work(
            &crate::domain::ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: item_b.revision,
                authority: crate::domain::WorkPlanningAuthority::Project,
                patch: crate::domain::WorkRevisionPatch {
                    title: Some("Edited on host B".into()),
                    ..Default::default()
                },
                actor: actor("coder/b"),
                idempotency_key: "edit-b".into(),
                updated_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let export_b = host_b
        .export_task_tree_with_notes(&project, "host-b")
        .unwrap()
        .tree;
    apply_tree(
        &mut host_a,
        &project,
        &export_b,
        true,
        Some("host-a"),
        "sync-b-to-a",
        4,
    )
    .unwrap();
    drop(host_a);

    let cli_a = verbs_for(&host_a_db, &project, "architect/a", "arch-a", false);
    let hit = cli_a
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(native_note_id.to_string()),
                ..Default::default()
            },
            at(5),
        )
        .unwrap();
    assert_eq!(
        hit.value["note"]["summary"],
        "Native note authored on host A"
    );

    // Querying the bare planning-record ID that admitted the native note echo must
    // NOT advertise an unresolvable `:shared-note-N` candidate for the excluded echo.
    let planning_record_id: String = {
        let store = SqliteStore::open(&host_a_db).unwrap();
        store
            .connection
            .query_row(
                "SELECT record_id FROM work_task_sync_admitted_notes
                 WHERE project_id = ?1 AND work_id = ?2 AND note_id = ?3",
                rusqlite::params![
                    project.0,
                    work.work_id.0.to_string(),
                    native_note_id.as_str()
                ],
                |row| row.get(0),
            )
            .unwrap()
    };
    let bare_err = cli_a
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(planning_record_id.clone()),
                ..Default::default()
            },
            at(5),
        )
        .expect_err("bare planning-record ID with only excluded native echo must not suggest a dead shared-note locator");
    let bare_guidance = bare_err.guidance();
    assert!(
        bare_guidance
            .next
            .iter()
            .all(|cmd| !cmd.contains(":shared-note-")),
        "bare planning-record ID must not suggest unresolvable :shared-note-N candidates: {:?}",
        bare_guidance.next
    );
}

#[test]
fn peer_unrestrict_with_decisions_label_preserves_late_admitted_decision() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let dir = tempfile::tempdir().unwrap();
    let host_a_db = dir.path().join("host_a.db");
    let host_b_db = dir.path().join("host_b.db");
    let project = ProjectId("peer-unrestrict-decisions-label".into());

    let mut host_a = SqliteStore::open(&host_a_db).unwrap();
    let work = host_a
        .create_work(
            &root_request(
                &project.0,
                "Task with late decision and restricted label",
                0,
            ),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial = host_a.export_task_tree(&project).unwrap();
    let mut host_b = SqliteStore::open(&host_b_db).unwrap();
    apply_tree(&mut host_b, &project, &initial, false, None, "sync-1", 1).unwrap();

    let late_body =
        "Late decision that must survive restricted + decisions label + peer unrestrict";
    let late_id = record_decision(
        &mut host_a,
        &project,
        work.work_id,
        late_body,
        "architect/a",
        "late-dec",
        2,
    );
    let with_late = host_a.export_task_tree(&project).unwrap();
    apply_tree(&mut host_b, &project, &with_late, false, None, "sync-2", 3).unwrap();

    let item_a = host_a.get_work_item(work.work_id).unwrap();
    host_a
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: item_a.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into(), "decisions".into()]),
                    ..Default::default()
                },
                actor: actor("architect/a"),
                idempotency_key: "restrict-with-decisions-label".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let restricted_tree = host_a.export_task_tree(&project).unwrap();
    assert!(restricted_tree.tasks[0].decisions.is_empty());
    apply_tree(
        &mut host_b,
        &project,
        &restricted_tree,
        false,
        None,
        "sync-3-restricted",
        5,
    )
    .unwrap();

    let mut peer_unrestricted = restricted_tree;
    peer_unrestricted.tasks[0]
        .labels
        .retain(|l| l != "restricted");
    assert!(peer_unrestricted.tasks[0].decisions.is_empty());

    apply_tree(
        &mut host_b,
        &project,
        &peer_unrestricted,
        false,
        None,
        "sync-4-peer-unrestrict",
        6,
    )
    .unwrap();

    let reexport_b = host_b.export_task_tree(&project).unwrap();
    assert_eq!(reexport_b.tasks[0].decisions.len(), 1);
    assert_eq!(reexport_b.tasks[0].decisions[0].id, late_id);
    assert_eq!(reexport_b.tasks[0].decisions[0].body, late_body);
}

#[test]
fn peer_unrestrict_with_new_decision_merges_union_and_holds_subsequent_omission() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};
    use crate::task_sync::{SharedActor, notes::SharedDecision};

    let dir = tempfile::tempdir().unwrap();
    let host_a_db = dir.path().join("host_a.db");
    let host_b_db = dir.path().join("host_b.db");
    let project = ProjectId("peer-unrestrict-with-new-decision".into());

    let mut host_a = SqliteStore::open(&host_a_db).unwrap();
    let work = host_a
        .create_work(
            &root_request(
                &project.0,
                "Task unrestricted by peer with a new decision",
                0,
            ),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial = host_a.export_task_tree(&project).unwrap();
    let mut host_b = SqliteStore::open(&host_b_db).unwrap();
    apply_tree(&mut host_b, &project, &initial, false, None, "sync-1", 1).unwrap();

    // 1. Late decision D1 admitted on Host B.
    let d1_body = "Earlier late decision D1 before restriction";
    let d1_id = record_decision(
        &mut host_a,
        &project,
        work.work_id,
        d1_body,
        "architect/a",
        "d1",
        2,
    );
    let with_d1 = host_a.export_task_tree(&project).unwrap();
    apply_tree(&mut host_b, &project, &with_d1, false, None, "sync-2", 3).unwrap();

    // 2. Task becomes restricted; decisions withheld; Host B admits restricted revision.
    let item_a = host_a.get_work_item(work.work_id).unwrap();
    host_a
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: item_a.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into()]),
                    ..Default::default()
                },
                actor: actor("architect/a"),
                idempotency_key: "restrict".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let restricted_tree = host_a.export_task_tree(&project).unwrap();
    assert!(restricted_tree.tasks[0].decisions.is_empty());
    apply_tree(
        &mut host_b,
        &project,
        &restricted_tree,
        false,
        None,
        "sync-3-restricted",
        5,
    )
    .unwrap();

    // 3a. Tampering with D1's body during peer unrestriction MUST still be held as shared_identity!
    let mut tampered = restricted_tree.clone();
    tampered.tasks[0].labels.retain(|l| l != "restricted");
    tampered.tasks[0].decisions.push(SharedDecision {
        id: d1_id.clone(),
        body: "Tampered body for D1".into(),
        author: SharedActor {
            actor_id: "architect/a".into(),
            actor_kind: "agent".into(),
        },
        recorded_at: at(2),
    });
    let tampered_result = apply_tree(
        &mut host_b,
        &project,
        &tampered,
        false,
        None,
        "sync-4-tampered",
        6,
    )
    .unwrap();
    let tampered_row = tampered_result
        .tasks
        .iter()
        .find(|row| row.task == work.work_id)
        .unwrap();
    assert_eq!(
        tampered_row.status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert_eq!(tampered_row.reason.as_deref(), Some("shared_identity"));

    // 3b. Peer C (which never saw D1) unrestricts AND adds a brand-new decision D2 in one sync.
    let d2_id = ObjectId::mint();
    let d2_body = "Peer C newly authored decision D2 during unrestriction";
    let mut peer_unrestricted_with_d2 = restricted_tree;
    peer_unrestricted_with_d2.tasks[0]
        .labels
        .retain(|l| l != "restricted");
    peer_unrestricted_with_d2.tasks[0]
        .decisions
        .push(SharedDecision {
            id: d2_id.clone(),
            body: d2_body.into(),
            author: SharedActor {
                actor_id: "architect/peer-c".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(6),
        });
    let applied_union = apply_tree(
        &mut host_b,
        &project,
        &peer_unrestricted_with_d2,
        false,
        None,
        "sync-4-peer-unrestrict-with-d2",
        7,
    )
    .unwrap();
    let union_row = applied_union
        .tasks
        .iter()
        .find(|row| row.task == work.work_id)
        .unwrap();
    assert_eq!(
        union_row.status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "peer unrestriction with a new decision must be admitted cleanly: {union_row:?}"
    );

    // Host B's export MUST carry the exact union [D1, D2], never dropping D1!
    let reexport_b = host_b.export_task_tree(&project).unwrap();
    let exported_ids: std::collections::BTreeMap<ObjectId, String> = reexport_b.tasks[0]
        .decisions
        .iter()
        .map(|dec| (dec.id.clone(), dec.body.clone()))
        .collect();
    assert_eq!(exported_ids.len(), 2);
    assert_eq!(exported_ids.get(&d1_id).map(String::as_str), Some(d1_body));
    assert_eq!(exported_ids.get(&d2_id).map(String::as_str), Some(d2_body));

    // 4. A consecutive import-only unrestricted revision (R4) from Peer C still omitting D1
    //    before Host B re-exports MUST be refused as decision_removal so D1 is never silently dropped!
    let mut consecutive_without_d1 = peer_unrestricted_with_d2.clone();
    consecutive_without_d1.tasks[0].title = "Consecutive unrestricted peer edit without D1".into();
    let consecutive_result = apply_tree(
        &mut host_b,
        &project,
        &consecutive_without_d1,
        false,
        None,
        "sync-5-consecutive-omitting-d1",
        8,
    )
    .unwrap();
    let consecutive_row = consecutive_result
        .tasks
        .iter()
        .find(|row| row.task == work.work_id)
        .unwrap();
    assert_eq!(
        consecutive_row.status,
        crate::storage::TaskSyncTaskStatus::Refused,
        "consecutive unrestricted import omitting D1 must be refused until union is exported"
    );
    assert_eq!(consecutive_row.reason.as_deref(), Some("decision_removal"));

    // 5. A SECOND restrict -> peer unrestrict cycle with new D3 imported BEFORE Host B exports
    //    MUST preserve the complete union [D1, D2, D3] (D1 must never drop on repeated cycles!).
    let mut second_restricted = peer_unrestricted_with_d2.clone();
    second_restricted.tasks[0].labels.push("restricted".into());
    second_restricted.tasks[0].labels.sort();
    second_restricted.tasks[0].decisions.clear();
    let applied_second_restricted = apply_tree(
        &mut host_b,
        &project,
        &second_restricted,
        false,
        None,
        "sync-6-second-restricted",
        9,
    )
    .unwrap();
    assert_eq!(
        applied_second_restricted
            .tasks
            .iter()
            .find(|row| row.task == work.work_id)
            .unwrap()
            .status,
        crate::storage::TaskSyncTaskStatus::Applied
    );

    let d3_id = ObjectId::mint();
    let d3_body = "Peer C decision D3 on second unrestriction cycle";
    let mut second_unrestricted_with_d2_d3 = peer_unrestricted_with_d2;
    second_unrestricted_with_d2_d3.tasks[0]
        .decisions
        .push(SharedDecision {
            id: d3_id.clone(),
            body: d3_body.into(),
            author: SharedActor {
                actor_id: "architect/peer-c".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(10),
        });
    second_unrestricted_with_d2_d3.tasks[0]
        .decisions
        .sort_by(|a, b| a.id.cmp(&b.id));
    let applied_second_union = apply_tree(
        &mut host_b,
        &project,
        &second_unrestricted_with_d2_d3,
        false,
        None,
        "sync-7-second-unrestrict-with-d2-d3",
        10,
    )
    .unwrap();
    assert_eq!(
        applied_second_union
            .tasks
            .iter()
            .find(|row| row.task == work.work_id)
            .unwrap()
            .status,
        crate::storage::TaskSyncTaskStatus::Applied
    );

    let reexport_after_second_cycle = host_b.export_task_tree(&project).unwrap();
    let exported_after_second: std::collections::BTreeMap<ObjectId, String> =
        reexport_after_second_cycle.tasks[0]
            .decisions
            .iter()
            .map(|dec| (dec.id.clone(), dec.body.clone()))
            .collect();
    assert_eq!(
        exported_after_second.len(),
        3,
        "second restrict/unrestrict cycle before export must preserve [D1, D2, D3]: {exported_after_second:?}"
    );
    assert_eq!(
        exported_after_second.get(&d1_id).map(String::as_str),
        Some(d1_body)
    );
    assert_eq!(
        exported_after_second.get(&d2_id).map(String::as_str),
        Some(d2_body)
    );
    assert_eq!(
        exported_after_second.get(&d3_id).map(String::as_str),
        Some(d3_body)
    );

    // Doctor/verify_all must validate all persisted decision first-admission rows cleanly.
    assert!(host_b.verify_all().unwrap().is_healthy());

    // All three decisions [D1, D2, D3] remain retrievable by original ID on Host B!
    drop(host_b);
    let cli_b = verbs_for(&host_b_db, &project, "coder/b", "coder-b", false);
    for (id, expected_body) in [(&d1_id, d1_body), (&d2_id, d2_body), (&d3_id, d3_body)] {
        let hit = cli_b
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(id.to_string()),
                    ..Default::default()
                },
                at(11),
            )
            .unwrap();
        assert_eq!(hit.value["note"]["summary"], expected_body);
    }
}

#[test]
fn portable_decision_append_enforces_cumulative_task_file_byte_limit_and_holder_flag() {
    use crate::domain::RecordWorkPlanningDecisionRequest;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("budget.db");
    let project = ProjectId("decision-byte-budget".into());
    let mut store = SqliteStore::open(&db).unwrap();
    let item = store
        .create_work(
            &root_request(&project.0, "Task with cumulative decision byte budget", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let _held = crate::storage::work::test_support::claim(
        &mut store,
        &item,
        "holder-session",
        "claim-budget",
        1,
        3600,
    );

    // 1. Live holder recording a decision reports non_holder: false; non-holder reports non_holder: true.
    let holder_cap = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: item.work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("holder-session".into()),
                body: "Holder-authored decision".into(),
                actor: actor("holder-session"),
                idempotency_key: "dec-holder".into(),
                recorded_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    assert!(!holder_cap.non_holder);
    assert!(holder_cap.decision);

    let non_holder_cap = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: item.work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("architect/main".into()),
                body: "Non-holder-authored decision".into(),
                actor: actor("architect/main"),
                idempotency_key: "dec-non-holder".into(),
                recorded_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    assert!(non_holder_cap.non_holder);
    assert!(non_holder_cap.decision);

    // 2. Append 60 KiB decisions until the 1 MiB (MAX_FILE_BYTES) task-file cap refuses cleanly.
    let chunk = "x".repeat(60 * 1024);
    let mut refused = None;
    for idx in 0..20 {
        let res = store.record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: item.work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("architect/main".into()),
                body: format!("chunk-{idx}:{chunk}"),
                actor: actor("architect/main"),
                idempotency_key: format!("dec-chunk-{idx}"),
                recorded_at: at(4 + idx),
            },
            &crate::DevelopmentNoopRedactor,
        );
        if let Err(err) = res {
            refused = Some(err.to_string());
            break;
        }
    }
    let err_text = refused.expect("cumulative decisions exceeding 1 MiB task-file cap must refuse");
    assert!(
        err_text.contains("exceed") && err_text.contains("1048576"),
        "refusal should cite the 1 MiB sync limit: {err_text}"
    );

    // The exported task file MUST stay strictly within MAX_FILE_BYTES and verify healthy!
    let exported = store.export_task_tree(&project).unwrap();
    assert_eq!(exported.tasks.len(), 1);
    let encoded = crate::task_sync::pretty(&exported.tasks[0]).unwrap();
    assert!(
        u64::try_from(encoded.len()).unwrap() <= crate::task_sync::directory::MAX_FILE_BYTES,
        "exported task file must stay within MAX_FILE_BYTES: {}",
        encoded.len()
    );
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn portable_decision_authoring_cost_stays_bounded_across_task_history() {
    use crate::domain::{
        RecordWorkPlanningDecisionRequest, ReviseWorkRequest, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let measure = |history_depth: i64| {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("author_cost.db");
        let project = ProjectId("decision-author-cost".into());
        let mut store = SqliteStore::open(&db).unwrap();
        let item = store
            .create_work(
                &root_request(&project.0, "History-heavy authoring task", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let mut rev = item.revision;
        for step in 1..=history_depth {
            let revised = store
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: item.work_id,
                        expected_revision: rev,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some(format!("Revision title {step}")),
                            ..Default::default()
                        },
                        actor: actor("architect/main"),
                        idempotency_key: format!("rev-{step}"),
                        updated_at: at(step),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            rev = revised.revision;
            let _obs = record_observation(
                &mut store,
                &project,
                item.work_id,
                &format!("Ordinary observation {step}"),
                &format!("obs-{step}"),
                100 + step,
            );
        }
        let current = store.get_work_item(item.work_id).unwrap();
        let _claim = crate::storage::work::test_support::claim(
            &mut store,
            &current,
            "holder-1",
            "claim-cost",
            200,
            3600,
        );
        crate::storage::work::cost::start();
        let cap = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: item.work_id,
                    expected_work_revision: current.revision,
                    session_id: SessionId("architect/main".into()),
                    body: "Bounded authoring decision".into(),
                    actor: actor("architect/main"),
                    idempotency_key: "dec-bounded".into(),
                    recorded_at: at(210),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        assert!(cap.decision);
        cost
    };

    let small_cost = measure(1);
    let large_cost = measure(15);
    assert!(
        small_cost["total"]["typed_work_object_decodes"]
            .get("work_event")
            .is_none(),
        "note --decision must not decode canonical work_event history: {small_cost}"
    );
    assert!(
        large_cost["total"]["typed_work_object_decodes"]
            .get("work_event")
            .is_none(),
        "note --decision must not decode canonical work_event history on deep tasks: {large_cost}"
    );
    assert_eq!(large_cost["total"]["note_index_visits"], 0);
}

#[test]
fn full_id_planning_record_lookup_does_not_scan_unrelated_admitted_notes() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let measure_probe = |extra_notes: usize, probe_decision_only_record: bool| -> (u64, u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let producer_db = dir.path().join("producer.db");
        let receiver_db = dir.path().join("receiver.db");
        let project = ProjectId("planning-record-lookup-cost".into());
        let notes_on_opts = crate::task_sync::TaskSyncExportOptions {
            include_notes: true,
            origin_machine: Some("producer".into()),
        };

        let mut producer = SqliteStore::open(&producer_db).unwrap();
        let mut receiver = SqliteStore::open(&receiver_db).unwrap();
        let work = producer
            .create_work(
                &root_request(&project.0, "Task with many admitted notes", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let t1 = producer
            .export_task_tree_with_options(&project, &notes_on_opts)
            .unwrap()
            .tree;
        apply_tree(
            &mut receiver,
            &project,
            &t1,
            true,
            Some("producer"),
            "init",
            1,
        )
        .unwrap();

        // Admit a title-only / decision-only planning record (0 new notes) or a 1-note planning record.
        if probe_decision_only_record {
            let item = producer.get_work_item(work.work_id).unwrap();
            producer
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: item.revision,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some("Title-only planning update".into()),
                            ..Default::default()
                        },
                        actor: actor("architect/main"),
                        idempotency_key: "title-only".into(),
                        updated_at: at(2),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        } else {
            let _ = record_observation(
                &mut producer,
                &project,
                work.work_id,
                "Target single admitted note",
                "target-note",
                2,
            );
        }
        let t2 = producer
            .export_task_tree_with_options(&project, &notes_on_opts)
            .unwrap()
            .tree;
        apply_tree(
            &mut receiver,
            &project,
            &t2,
            true,
            Some("producer"),
            "probe-rec",
            3,
        )
        .unwrap();
        let target_planning_record_id: String = receiver
            .connection
            .query_row(
                "SELECT record_id FROM work_task_sync_planning_members
                 WHERE project_id = ?1 AND work_id = ?2
                 ORDER BY position DESC LIMIT 1",
                rusqlite::params![project.0, work.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();

        // Admit `extra_notes` unrelated late notes in subsequent revision(s).
        for idx in 0..extra_notes {
            let _ = record_observation(
                &mut producer,
                &project,
                work.work_id,
                &format!("Unrelated admitted note {idx}"),
                &format!("extra-note-{idx}"),
                10 + idx as i64,
            );
        }
        let t3 = producer
            .export_task_tree_with_options(&project, &notes_on_opts)
            .unwrap()
            .tree;
        apply_tree(
            &mut receiver,
            &project,
            &t3,
            true,
            Some("producer"),
            "extra-notes",
            200,
        )
        .unwrap();
        drop(receiver);
        drop(producer);

        let cli = verbs_for(&receiver_db, &project, "coder/recv", "coder-recv", false);
        crate::storage::work::cost::start();
        let _ = cli.show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(target_planning_record_id),
                ..Default::default()
            },
            at(300),
        );
        let cost = crate::storage::work::cost::finish();
        let planning_steps = cost["total"]["sql"]
            .get("lookup_full_id_planning_records")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        let admitted_calls = cost["total"]["sql"]
            .get("lookup_full_id_planning_admitted_notes")
            .and_then(|s| s["calls"].as_u64())
            .unwrap_or(0);
        let admitted_steps = cost["total"]["sql"]
            .get("lookup_full_id_planning_admitted_notes")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        (planning_steps, admitted_calls, admitted_steps)
    };

    let (small_steps, small_calls, small_admitted_steps) = measure_probe(2, true);
    let (large_steps, large_calls, large_admitted_steps) = measure_probe(60, true);
    assert!(
        small_steps.abs_diff(large_steps) <= 8 && large_steps < 80,
        "decision-only/title-only planning record lookup must stay O(1) across unrelated admitted notes: {small_steps} vs {large_steps}"
    );
    assert_eq!(small_calls, 0);
    assert_eq!(large_calls, 0);
    assert_eq!(small_admitted_steps, 0);
    assert_eq!(large_admitted_steps, 0);

    let (small_note_steps, small_note_calls, small_note_admitted_steps) = measure_probe(2, false);
    let (large_note_steps, large_note_calls, large_note_admitted_steps) = measure_probe(60, false);
    assert!(
        small_note_steps.abs_diff(large_note_steps) <= 8 && large_note_steps < 80,
        "single-note planning record seek must stay O(1) across later unrelated admitted notes: {small_note_steps} vs {large_note_steps}"
    );
    assert_eq!(small_note_calls, 1);
    assert_eq!(large_note_calls, 1);
    assert!(
        small_note_admitted_steps.abs_diff(large_note_admitted_steps) <= 8
            && large_note_admitted_steps < 80,
        "keyed admitted-note PK seek must stay O(1) across unrelated admitted notes: {small_note_admitted_steps} vs {large_note_admitted_steps}"
    );
}

#[test]
fn retains_handles_large_sorted_decision_sets_and_enforces_immutability() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("retains.db");
    let project = ProjectId("retains-linear".into());
    let mut store = SqliteStore::open(&db).unwrap();
    let _work = store
        .create_work(
            &root_request(&project.0, "Retains linearity test", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut base = store.export_task_tree(&project).unwrap().tasks.remove(0);
    let mut decisions: Vec<crate::task_sync::notes::SharedDecision> = (0..2_000)
        .map(|idx| crate::task_sync::notes::SharedDecision {
            id: ObjectId::mint(),
            body: format!("D-{idx}"),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/main".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(1),
        })
        .collect();
    decisions.sort_by(|a, b| a.id.cmp(&b.id));
    base.decisions = decisions;

    // Adding one new decision while retaining all 2,000 sorted decisions succeeds cleanly.
    let mut extended = base.clone();
    extended
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::mint(),
            body: "D-new".into(),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/main".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(2),
        });
    extended.decisions.sort_by(|a, b| a.id.cmp(&b.id));
    crate::task_sync::shared::retains(&base, &extended).unwrap();

    // Removing one retained decision refuses with `decision_removal`.
    let mut removed = base.clone();
    removed.decisions.remove(1_000);
    let err = crate::task_sync::shared::retains(&base, &removed).unwrap_err();
    assert_eq!(err.reason, "decision_removal");

    // Mutating one retained decision body refuses with `shared_identity`.
    let mut mutated = base.clone();
    mutated.decisions[1_000].body = "tampered".into();
    let err = crate::task_sync::shared::retains(&base, &mutated).unwrap_err();
    assert_eq!(err.reason, "shared_identity");

    // Unsorted fallback path preserves exact same checks.
    let mut unsorted_after = extended.clone();
    unsorted_after.decisions.reverse();
    crate::task_sync::shared::retains(&base, &unsorted_after).unwrap();
}

#[test]
fn unavailable_full_id_guidance_reflects_restricted_and_closed_tasks() {
    use crate::domain::{
        DisposeWorkRequest, ReviseWorkRequest, WorkDisposition, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("unavailable-guidance".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    let restricted_work = producer
        .create_work(
            &root_request(&project.0, "Restricted task guidance", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let closed_work = producer
        .create_work(
            &root_request(&project.0, "Closed task guidance", 1),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Record a decision on A, then restrict before exchange.
    let dec_id = record_decision(
        &mut producer,
        &project,
        restricted_work.work_id,
        "Local decision withheld by restriction",
        "architect/a",
        "dec-withheld",
        2,
    );
    let item = producer.get_work_item(restricted_work.work_id).unwrap();
    producer
        .revise_work(
            &ReviseWorkRequest {
                work_id: restricted_work.work_id,
                expected_revision: item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into()]),
                    ..Default::default()
                },
                actor: actor("architect/a"),
                idempotency_key: "restrict-before-sync".into(),
                updated_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Cancel the second task before exchange.
    let closed_item = producer.get_work_item(closed_work.work_id).unwrap();
    producer
        .dispose_work(
            &DisposeWorkRequest {
                work_id: closed_work.work_id,
                expected_work_revision: closed_item.revision,
                disposition: WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "Cancelled outside test".into(),
                actor: actor("architect/a"),
                idempotency_key: "cancel-before-sync".into(),
                disposed_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let tree = producer.export_task_tree(&project).unwrap();
    apply_tree(&mut receiver, &project, &tree, false, None, "sync-1", 5).unwrap();
    drop(producer);
    drop(receiver);

    // Producer A can STILL read its own local decision on the restricted task.
    let cli_a = verbs_for(&producer_db, &project, "architect/a", "arch-a", false);
    let local_hit = cli_a
        .show_records(
            &restricted_work.short_ref,
            &ShowInput {
                note: Some(dec_id.to_string()),
                ..Default::default()
            },
            at(6),
        )
        .unwrap();
    assert_eq!(
        local_hit.value["note"]["summary"],
        "Local decision withheld by restriction"
    );

    // Receiver B gets restricted-specific guidance (not "--decision" authoring advice).
    let cli_b = verbs_for(&receiver_db, &project, "coder/b", "coder-b", false);
    let restricted_failure = cli_b
        .show_records(
            &restricted_work.short_ref,
            &ShowInput {
                note: Some(dec_id.to_string()),
                ..Default::default()
            },
            at(7),
        )
        .unwrap_err();
    let restricted_err = restricted_failure.error.to_string();
    assert!(
        restricted_err.contains("restricted") && restricted_err.contains("withholds"),
        "restricted task refusal should explain restriction withholding: {restricted_err}"
    );
    assert!(
        !restricted_err.contains("--decision"),
        "restricted task refusal must not suggest --decision: {restricted_err}"
    );
    assert!(
        restricted_failure.guidance().next.is_empty(),
        "restricted task refusal must not emit a --notes window command: {:?}",
        restricted_failure.guidance().next
    );
    let restricted_remedy =
        crate::verbs::store_error_value(&restricted_failure.error)["error"]["details"]["remedy"]
            .as_str()
            .unwrap()
            .to_owned();
    assert!(
        !restricted_remedy.contains("printed beside the note")
            && !restricted_remedy.contains("--notes"),
        "restricted task remedy must not direct callers to --notes: {restricted_remedy}"
    );

    // Receiver B on the cancelled task gets non-open guidance (not "--decision" authoring advice).
    let missing_id = ObjectId::mint();
    let closed_failure = cli_b
        .show_records(
            &closed_work.short_ref,
            &ShowInput {
                note: Some(missing_id.to_string()),
                ..Default::default()
            },
            at(8),
        )
        .unwrap_err();
    let closed_err = closed_failure.error.to_string();
    assert!(
        closed_err.contains("non-open"),
        "closed task refusal should reflect non-open lifecycle: {closed_err}"
    );
    assert!(
        !closed_err.contains("--decision"),
        "closed task refusal must not suggest --decision: {closed_err}"
    );
    assert!(
        closed_failure.guidance().next.is_empty(),
        "non-open task refusal must not emit a --notes window command: {:?}",
        closed_failure.guidance().next
    );
    let closed_remedy = crate::verbs::store_error_value(&closed_failure.error)["error"]["details"]
        ["remedy"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        closed_remedy.contains("task-sync sync")
            && !closed_remedy.contains("printed beside the note"),
        "non-open task remedy must not direct callers to --notes: {closed_remedy}"
    );
}

#[test]
fn import_origin_decisions_counted_in_authoring_and_import_budget() {
    use crate::domain::RecordWorkPlanningDecisionRequest;

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("origin-decision-budget".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task imported with origin-only decisions", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let chunk = "o".repeat(60 * 1024);
    for idx in 0..9 {
        let _ = record_decision(
            &mut producer,
            &project,
            work.work_id,
            &format!("ORIGIN_DEC_{idx}:{chunk}"),
            "architect/producer",
            &format!("orig-dec-{idx}"),
            1 + idx,
        );
    }
    let tree = producer.export_task_tree(&project).unwrap();
    assert_eq!(tree.tasks[0].decisions.len(), 9);
    drop(producer);

    // Import solely via `import_task_tree` (creates immutable ImportOrigin with ZERO
    // rows in `work_task_sync_note_first_admissions`!).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    receiver
        .import_task_tree(&project, &actor("importer"), &tree, false, at(20))
        .unwrap();
    let admission_rows: i64 = receiver
        .connection
        .query_row(
            "SELECT count(*) FROM work_task_sync_note_first_admissions WHERE project_id = ?1 AND work_id = ?2",
            rusqlite::params![project.0, work.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        admission_rows, 0,
        "import_task_tree must leave decisions in ImportOrigin only"
    );

    // Appending nine local 60 KiB decisions MUST refuse before the merged file exceeds 1 MiB.
    let item = receiver.get_work_item(work.work_id).unwrap();
    let local_chunk = "l".repeat(60 * 1024);
    let mut refused = None;
    for idx in 0..9 {
        let res = receiver.record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("architect/receiver".into()),
                body: format!("LOCAL_DEC_{idx}:{local_chunk}"),
                actor: actor("architect/receiver"),
                idempotency_key: format!("local-dec-{idx}"),
                recorded_at: at(30 + idx),
            },
            &crate::DevelopmentNoopRedactor,
        );
        if let Err(err) = res {
            refused = Some(err.to_string());
            break;
        }
    }
    let err = refused.expect("authoring budget must account for ImportOrigin-only decisions");
    assert!(
        err.contains("exceed") && err.contains("1048576"),
        "authoring refusal should cite 1 MiB limit: {err}"
    );
    let exported = receiver.export_task_tree(&project).unwrap();
    let encoded = crate::task_sync::pretty(&exported.tasks[0]).unwrap();
    assert!(
        u64::try_from(encoded.len()).unwrap() <= crate::task_sync::directory::MAX_FILE_BYTES,
        "exported task file must stay within MAX_FILE_BYTES: {}",
        encoded.len()
    );

    // Prospective import budget must ALSO count ImportOrigin-only decisions!
    let mut incoming_doc = tree.tasks[0].clone();
    incoming_doc.decisions.clear();
    let peer_chunk = "p".repeat(60 * 1024);
    for idx in 0..9 {
        incoming_doc
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: ObjectId::mint(),
                body: format!("PEER_DEC_{idx}:{peer_chunk}"),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/peer".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: at(50),
            });
    }
    incoming_doc.decisions.sort_by(|a, b| a.id.cmp(&b.id));
    let budget_err = receiver
        .work_read_snapshot(|store| {
            crate::storage::work::task_sync::with_origin_scope(&store.connection, || {
                crate::storage::work::task_sync::shared::validate_prospective_decision_budget(
                    &store.connection,
                    &item,
                    &incoming_doc,
                    None,
                    &ExportProfile {
                        include_notes: false,
                        origin_machine: None,
                    },
                )
            })
        })
        .unwrap_err()
        .to_string();
    assert!(
        budget_err.contains("decision_size_limit") && budget_err.contains("1048576"),
        "prospective import budget must count ImportOrigin decisions: {budget_err}"
    );
}

#[test]
fn full_id_lookup_stays_bounded_with_many_same_task_remote_associations() {
    let measure = |assoc_count: usize| -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("remote_assoc_cost.db");
        let project = ProjectId("remote-assoc-cost".into());
        let mut store = SqliteStore::open(&db).unwrap();
        let work = store
            .create_work(
                &root_request(&project.0, "Task with many remote associations", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let dec_id = record_decision(
            &mut store,
            &project,
            work.work_id,
            "Decision looked up beside many remote verification associations",
            "architect/main",
            "dec-remote-assoc",
            1,
        );
        let root_id_str = work.root_id.0.to_string();
        let work_id_str = work.work_id.0.to_string();
        let mut next_root_pos: i64 = store
            .connection
            .query_row(
                "SELECT COALESCE(MAX(position), 0) FROM work_feed_entries WHERE feed_kind = 'root_work' AND feed_id = ?1",
                [&root_id_str],
                |row| row.get(0),
            )
            .unwrap();
        let tx = store.connection.transaction().unwrap();
        for idx in 0..assoc_count {
            let obj_id = ObjectId::mint();
            let payload = serde_json::json!({
                "project_id": project.0,
                "request": {
                    "association": {
                        "binding": {
                            "work_id": work_id_str,
                        }
                    }
                },
                "seq": idx,
            });
            tx.execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json) VALUES (?1, 'remote_verification_association', ?2)",
                rusqlite::params![obj_id.as_str(), serde_json::to_vec(&payload).unwrap()],
            )
            .unwrap();
            next_root_pos += 1;
            tx.execute(
                "INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id, work_id)
                 VALUES ('root_work', ?1, ?2, 'remote_verification_association', ?3, ?4)",
                rusqlite::params![&root_id_str, next_root_pos, obj_id.as_str(), &work_id_str],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(store);

        let cli = verbs_for(&db, &project, "coder/local", "coder-local", false);
        crate::storage::work::cost::start();
        let hit = cli
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(dec_id.to_string()),
                    ..Default::default()
                },
                at(10),
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        assert_eq!(hit.value["note"]["kind"], "decision");
        cost["total"]["sql"]
            .get("lookup_full_id_native_notes")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0)
    };

    let small_steps = measure(2);
    let large_steps = measure(250);
    assert!(
        small_steps.abs_diff(large_steps) <= 20 && large_steps < 250,
        "remote_verification_association branch must drive from objects PK instead of scanning same-task associations: {small_steps} vs {large_steps}"
    );
}

#[test]
fn decision_preserves_leading_and_trailing_whitespace_verbatim_cli_and_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("decision-verbatim-whitespace".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(
                &project.0,
                "Task preserving verbatim decision whitespace",
                0,
            ),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(producer);

    let cli_verbatim = "    fn keep_indent() {\n        run();\n    }\n";
    let mcp_verbatim = "\n  indented_mcp_block();\n  second_line();\n\n";

    // Author via CLI (`AgentVerbs`) and via MCP (`AgentVerbs::for_mcp`).
    let cli_a = verbs_for(&producer_db, &project, "architect/cli", "arch-cli", false);
    let cli_rec = cli_a
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: cli_verbatim.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(1),
        )
        .unwrap();
    let cli_dec_id = cli_rec.value["evidence"].as_str().unwrap().to_owned();

    let mcp_a = verbs_for(&producer_db, &project, "architect/mcp", "arch-mcp", true);
    let mcp_rec = mcp_a
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: mcp_verbatim.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(2),
        )
        .unwrap();
    let mcp_dec_id = mcp_rec.value["evidence"].as_str().unwrap().to_owned();

    // Exact UTF-8 byte limit must be checked on the raw supplied bytes (including leading spaces).
    let oversized = format!(" {}", "z".repeat(crate::domain::MAX_WORK_NOTE_BYTES));
    assert!(
        cli_a
            .note(
                &NoteInput {
                    work_ref: Some(work.short_ref.clone()),
                    text: oversized,
                    status: false,
                    decision: true,
                    refs: Vec::new(),
                },
                at(3),
            )
            .is_err(),
        "decision exceeding MAX_WORK_NOTE_BYTES including leading whitespace must refuse"
    );

    // Ordinary notes keep existing trim normalization unchanged.
    let ord = cli_a
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: "   ordinary trimmed note   ".into(),
                status: false,
                decision: false,
                refs: Vec::new(),
            },
            at(4),
        )
        .unwrap();
    let ord_id = ord.value["evidence"].as_str().unwrap().to_owned();
    let ord_detail = cli_a
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(ord_id),
                ..Default::default()
            },
            at(5),
        )
        .unwrap();
    assert_eq!(ord_detail.value["note"]["summary"], "ordinary trimmed note");

    // Sync with notes_included: false to an independent receiver and verify verbatim text on both stores!
    let producer = SqliteStore::open(&producer_db).unwrap();
    let tree = producer.export_task_tree(&project).unwrap();
    drop(producer);
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(&mut receiver, &project, &tree, false, None, "sync-ws", 6).unwrap();
    drop(receiver);

    let cli_b = verbs_for(&receiver_db, &project, "coder/b", "coder-b", false);
    for (id, expected) in [(&cli_dec_id, cli_verbatim), (&mcp_dec_id, mcp_verbatim)] {
        let local_view = cli_a
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(id.clone()),
                    ..Default::default()
                },
                at(7),
            )
            .unwrap();
        assert_eq!(local_view.value["note"]["summary"], expected);

        let recv_view = cli_b
            .show_records(
                &work.short_ref,
                &ShowInput {
                    note: Some(id.clone()),
                    ..Default::default()
                },
                at(8),
            )
            .unwrap();
        assert_eq!(recv_view.value["note"]["summary"], expected);
    }
}

#[test]
fn selected_import_resolves_initial_origin_note_by_original_id_and_guides_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("selected-origin-note-id".into());
    let notes_on_opts = crate::task_sync::TaskSyncExportOptions {
        include_notes: true,
        origin_machine: Some("producer".into()),
    };

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task imported with initial shared note", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let note_body = "Initial ordinary shareable note arriving via selected import";
    let note_id = record_observation(
        &mut producer,
        &project,
        work.work_id,
        note_body,
        "init-share-note",
        1,
    );
    let tree = producer
        .export_task_tree_with_options(&project, &notes_on_opts)
        .unwrap()
        .tree;
    assert_eq!(tree.tasks[0].notes.len(), 1);
    drop(producer);

    // Import via `import_task_tree` (same `WorkOrigin::Local` + `IMPORT_TOOL` provenance
    // and zero baseline planning rows as `task-sync import --task UUID` before ordinary import).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    receiver
        .import_task_tree(&project, &actor("importer"), &tree, false, at(2))
        .unwrap();
    let imported = receiver.get_work_item(work.work_id).unwrap();
    assert_eq!(imported.origin, crate::WorkOrigin::Local);
    drop(receiver);

    // Original note ID MUST resolve and preserve the inherited `:1` locator!
    let cli_b = verbs_for(&receiver_db, &project, "coder/b", "coder-b", false);
    let hit = cli_b
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(note_id.to_string()),
                ..Default::default()
            },
            at(3),
        )
        .unwrap();
    assert_eq!(hit.value["note"]["summary"], note_body);
    assert_eq!(hit.value["note"]["original_id"], note_id.as_str());
    assert!(
        hit.value["note"]["locator"]
            .as_str()
            .is_some_and(|loc| loc.ends_with(":1")),
        "selected-import origin note must preserve inherited :1 locator: {}",
        hit.value["note"]
    );

    // Unknown full ID on the selected-import task MUST emit synced unavailable-ID guidance!
    let missing_id = ObjectId::mint();
    let miss_err = cli_b
        .show_records(
            &work.short_ref,
            &ShowInput {
                note: Some(missing_id.to_string()),
                ..Default::default()
            },
            at(4),
        )
        .unwrap_err()
        .error
        .to_string();
    assert!(
        miss_err.contains("not available on this task on this host"),
        "selected-import task should emit synced unavailable-ID guidance: {miss_err}"
    );
}

#[test]
fn decision_authoring_budget_counts_unexported_notes_when_notes_included() {
    use crate::domain::RecordWorkPlanningDecisionRequest;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notes-included-budget.db");
    let project = ProjectId("notes-included-decision-budget".into());
    let notes_on_opts = crate::task_sync::TaskSyncExportOptions {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(
                &project.0,
                "Notes-enabled task with local note and decisions",
                0,
            ),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    // Establish an enrolled `notes_included: true` baseline with zero notes on the task.
    let initial_tree = store
        .export_task_tree_with_options(&project, &notes_on_opts)
        .unwrap()
        .tree;
    apply_tree(
        &mut store,
        &project,
        &initial_tree,
        true,
        Some("host-a"),
        "enroll",
        1,
    )
    .unwrap();

    // Add a local eligible near-64 KiB ordinary observation BEFORE the next exchange.
    let large_note = "n".repeat(crate::domain::MAX_WORK_NOTE_BYTES - 128);
    let _note_id = record_observation(
        &mut store,
        &project,
        work.work_id,
        &large_note,
        "large-local-note",
        2,
    );

    // Author 64 KiB ASCII decisions until refused: MUST refuse before the real notes-included
    // export exceeds `MAX_FILE_BYTES` (1 MiB)!
    let item = store.get_work_item(work.work_id).unwrap();
    let dec_chunk = "d".repeat(63 * 1024);
    let mut refused = None;
    for idx in 0..17 {
        let res = store.record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("architect/main".into()),
                body: format!("DEC_{idx}:{dec_chunk}"),
                actor: actor("architect/main"),
                idempotency_key: format!("notes-on-dec-{idx}"),
                recorded_at: at(10 + idx),
            },
            &crate::DevelopmentNoopRedactor,
        );
        if let Err(err) = res {
            refused = Some(err.to_string());
            break;
        }
    }
    let err = refused.expect("authoring budget must account for unexported local notes");
    assert!(
        err.contains("exceed") && err.contains("1048576"),
        "refusal should cite 1 MiB limit: {err}"
    );

    // Real notes-included export MUST succeed and stay strictly within MAX_FILE_BYTES!
    let exported = store
        .export_task_tree_with_options(&project, &notes_on_opts)
        .unwrap()
        .tree;
    assert_eq!(exported.tasks[0].notes.len(), 1);
    let encoded = crate::task_sync::pretty(&exported.tasks[0]).unwrap();
    assert!(
        u64::try_from(encoded.len()).unwrap() <= crate::task_sync::directory::MAX_FILE_BYTES,
        "exported notes-included task file must stay within MAX_FILE_BYTES: {}",
        encoded.len()
    );
}

#[test]
fn unadmitted_native_decisions_probe_ignores_remote_verification_associations() {
    let measure = |assoc_count: usize| -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("recovery_decision_cost.db");
        let project = ProjectId("recovery-decision-cost".into());
        let mut store = SqliteStore::open(&db).unwrap();
        let work = store
            .create_work(
                &root_request(
                    &project.0,
                    "Task recovering decision beside remote associations",
                    0,
                ),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let dec_id = record_decision(
            &mut store,
            &project,
            work.work_id,
            "Unadmitted decision checked during notes-off recovery",
            "architect/main",
            "dec-recovery-cost",
            1,
        );
        let root_id_str = work.root_id.0.to_string();
        let work_id_str = work.work_id.0.to_string();
        let mut next_root_pos: i64 = store
            .connection
            .query_row(
                "SELECT COALESCE(MAX(position), 0) FROM work_feed_entries WHERE feed_kind = 'root_work' AND feed_id = ?1",
                [&root_id_str],
                |row| row.get(0),
            )
            .unwrap();
        let tx = store.connection.transaction().unwrap();
        for idx in 0..assoc_count {
            let obj_id = ObjectId::mint();
            let payload = serde_json::json!({
                "project_id": project.0,
                "request": {
                    "association": {
                        "binding": {
                            "work_id": work_id_str,
                        }
                    }
                },
                "seq": idx,
            });
            tx.execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json) VALUES (?1, 'remote_verification_association', ?2)",
                rusqlite::params![obj_id.as_str(), serde_json::to_vec(&payload).unwrap()],
            )
            .unwrap();
            next_root_pos += 1;
            tx.execute(
                "INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id, work_id)
                 VALUES ('root_work', ?1, ?2, 'remote_verification_association', ?3, ?4)",
                rusqlite::params![&root_id_str, next_root_pos, obj_id.as_str(), &work_id_str],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let candidates = std::collections::BTreeSet::from([dec_id.clone()]);
        crate::storage::work::cost::start();
        let found = store
            .task_sync_unadmitted_native_decisions(&project, work.work_id, &candidates)
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        assert_eq!(found, vec![dec_id]);
        cost["total"]["sql"]
            .get("is_native_decision_for_item")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0)
    };

    let small_steps = measure(2);
    let large_steps = measure(250);
    assert!(
        small_steps.abs_diff(large_steps) <= 10 && large_steps < 80,
        "decision recovery probe must stay O(1) regardless of remote verification associations: {small_steps} vs {large_steps}"
    );
}

#[test]
fn decision_retry_after_native_title_edit_replays_original_id_and_timestamp() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("decision-retry.db");
    let project = ProjectId("decision-retry-after-edit".into());

    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(&project.0, "Initial title before decision", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);

    let arch_cli = verbs_for(&db, &project, "architect/main", "arch-session-1", false);
    let body = "Exact architectural decision that must replay across native edits";
    let first = arch_cli
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(1),
        )
        .unwrap();
    let first_id = first.value["evidence"].as_str().unwrap().to_owned();
    // Structured receipt guidance carries the public-sharing disclosure for CLI --json / MCP!
    let reminders = first.value["reminders"]
        .as_array()
        .expect("decision receipt must include structured reminders");
    assert!(
        reminders.iter().any(|r| {
            r.as_str().is_some_and(|s| {
                s.contains("syncs with the task") && s.contains("may become public")
            })
        }),
        "structured decision receipt must disclose public sharing: {}",
        first.value
    );

    // Coder edits the task title (bumping work.revision 1 -> 2).
    let mut store = SqliteStore::open(&db).unwrap();
    let current = store.get_work_item(work.work_id).unwrap();
    store
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: current.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    title: Some("Coder updated title after decision".into()),
                    ..Default::default()
                },
                actor: actor("coder/main"),
                idempotency_key: "coder-title-edit".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);

    // Architect retries the exact same decision command at a later timestamp:
    // MUST replay the exact original ID and timestamp, minting zero duplicate decisions!
    let retry = arch_cli
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(3),
        )
        .unwrap();
    let retry_id = retry.value["evidence"].as_str().unwrap().to_owned();
    assert_eq!(
        retry_id, first_id,
        "retry after title edit must replay exact decision ID"
    );

    let store = SqliteStore::open(&db).unwrap();
    let count: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries WHERE feed_kind = 'work_planning_decision' AND feed_id = ?1",
            [work.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 1,
        "retry after native edit must not mint a second decision"
    );
    let (dec, _) = store
        .lookup_planning_decision(
            &project,
            work.work_id,
            &ObjectId::from_stored(first_id).unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(dec.recorded_at, at(1));
    assert_eq!(dec.body, body);
}

#[test]
fn decision_authoring_budget_counts_handoff_activity_episodes_on_same_run() {
    use crate::domain::{
        AcceptWorkHandoffRequest, OfferWorkHandoffRequest, RecordWorkPlanningDecisionRequest,
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("handoff-budget.db");
    let project = ProjectId("decision-handoff-budget".into());
    let machine = "host-handoff";
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(machine.into()),
    };

    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(&project.0, "Task with multiple handoffs on one run", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    // Record a notes-off folder head with `origin_machine` configured.
    let initial = store.export_task_sync_folder(&project, &profile).unwrap();
    let tree = initial.tree;
    let basis = initial.export_basis;
    store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project,
                actor: &actor("importer"),
                tree: &tree,
                export_basis: &basis,
                profile: &profile,
                complete: true,
                now: at(1),
            },
            "init-handoff-budget",
        )
        .unwrap();
    let folder_head = crate::storage::work::task_sync::folder_head::FolderHead {
        project_id: project.clone(),
        profile: profile.clone(),
        previous: None,
        reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
        cut: crate::task_sync::progress::ExportCut {
            position: 1,
            anchor: None,
        },
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: None,
        disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &folder_head).unwrap();
    tx.commit().unwrap();

    // Claim once, then accept TWO handoffs within the same run (1 work_claims row, 3 episodes!).
    let item = store.get_work_item(work.work_id).unwrap();
    let claim1 = crate::storage::work::test_support::claim(
        &mut store, &item, "coder-1", "claim-h1", 2, 3600,
    );
    let offer1 = store
        .offer_work_handoff(
            &OfferWorkHandoffRequest {
                work_id: work.work_id,
                run_id: claim1.run_id,
                expected_work_revision: item.revision,
                claim_id: claim1.claim_id,
                claim_fence: claim1.fence,
                from: SessionId("coder-1".into()),
                to: SessionId("coder-2".into()),
                ttl_seconds: 3600,
                checkpoint_summary: "handoff 1".into(),
                actor: actor("coder-1"),
                idempotency_key: "offer-1".into(),
                offered_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let claim2 = store
        .accept_work_handoff(
            &AcceptWorkHandoffRequest {
                work_id: work.work_id,
                offer_id: offer1.offer_id,
                to: SessionId("coder-2".into()),
                actor: actor("coder-2"),
                idempotency_key: "accept-1".into(),
                accepted_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let offer2 = store
        .offer_work_handoff(
            &OfferWorkHandoffRequest {
                work_id: work.work_id,
                run_id: claim2.run_id,
                expected_work_revision: item.revision,
                claim_id: claim2.claim_id,
                claim_fence: claim2.fence,
                from: SessionId("coder-2".into()),
                to: SessionId("coder-3".into()),
                ttl_seconds: 3600,
                checkpoint_summary: "handoff 2".into(),
                actor: actor("coder-2"),
                idempotency_key: "offer-2".into(),
                offered_at: at(5),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let _claim3 = store
        .accept_work_handoff(
            &AcceptWorkHandoffRequest {
                work_id: work.work_id,
                offer_id: offer2.offer_id,
                to: SessionId("coder-3".into()),
                actor: actor("coder-3"),
                idempotency_key: "accept-2".into(),
                accepted_at: at(6),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Verify the SQLite budget activity matches the real exported activity (all 3 handoff episodes!).
    let exported_before = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree;
    assert_eq!(exported_before.tasks[0].activity[machine].len(), 3);
    let item_now = store.get_work_item(work.work_id).unwrap();
    let budget_activity = store
        .work_read_snapshot(|s| {
            crate::storage::work::task_sync::with_origin_scope(&s.connection, || {
                crate::storage::work::task_sync::shared::capture_activity_for_budget(
                    &s.connection,
                    &item_now,
                    Some(machine),
                )
            })
        })
        .unwrap();
    assert_eq!(budget_activity, exported_before.tasks[0].activity);

    // Seed 16 setup decisions in one transaction so remaining capacity is ~30 KiB (< 64 KiB note cap).
    store
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "HDEC",
            'h',
            62 * 1024,
            &actor("architect/main"),
            at(10),
        )
        .unwrap();
    let exported_mid = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree;
    let with_activity_bytes = crate::task_sync::pretty(&exported_mid.tasks[0])
        .unwrap()
        .len();
    let mut without_activity_doc = exported_mid.tasks[0].clone();
    without_activity_doc.activity.clear();
    let without_activity_bytes = crate::task_sync::pretty(&without_activity_doc)
        .unwrap()
        .len();
    let activity_overhead = with_activity_bytes
        .checked_sub(without_activity_bytes)
        .expect("3 handoff activity episodes must add serialized bytes");
    assert!(
        activity_overhead >= 300,
        "3 handoff episodes should add substantial serialized bytes, got {activity_overhead}"
    );

    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    // Measure exact per-decision JSON framing overhead by sizing one probe decision
    // against a cloned document, then pick a body that fits WITHOUT the 3 handoff
    // episodes and exceeds MAX_FILE_BYTES WITH them.
    let mut probe_doc = exported_mid.tasks[0].clone();
    probe_doc
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("a".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/main")),
            recorded_at: at(30),
        });
    let empty_decision_overhead = crate::task_sync::pretty(&probe_doc)
        .unwrap()
        .len()
        .checked_sub(with_activity_bytes)
        .unwrap();
    let max_body_with_activity = limit - with_activity_bytes - empty_decision_overhead;
    let boundary_body_len = max_body_with_activity + activity_overhead / 2;
    assert!(
        without_activity_bytes + empty_decision_overhead + boundary_body_len < limit,
        "boundary decision must fit if handoff activity were ignored"
    );
    assert!(
        with_activity_bytes + empty_decision_overhead + boundary_body_len > limit,
        "boundary decision must exceed MAX_FILE_BYTES once handoff activity is counted"
    );
    let err = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "b".repeat(boundary_body_len),
                actor: actor("architect/main"),
                idempotency_key: "hdec-boundary-over".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("boundary decision exceeding 1 MiB due to 3 handoff episodes must be refused");
    assert!(
        err.to_string().contains("1048576"),
        "refusal should cite the 1 MiB limit: {err}"
    );

    // A decision sized just inside the remaining budget WITH the 3 handoff episodes succeeds
    // and exports cleanly within MAX_FILE_BYTES.
    store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "f".repeat(max_body_with_activity.saturating_sub(16)),
                actor: actor("architect/main"),
                idempotency_key: "hdec-boundary-fit".into(),
                recorded_at: at(31),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect("decision within remaining budget after handoff episodes must succeed");
    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree;
    let encoded = crate::task_sync::pretty(&exported.tasks[0]).unwrap();
    assert!(
        u64::try_from(encoded.len()).unwrap() <= crate::task_sync::directory::MAX_FILE_BYTES,
        "exported task file with 3 handoff episodes must stay within MAX_FILE_BYTES: {}",
        encoded.len()
    );
}

#[test]
fn decision_retry_succeeds_after_restriction_lifted_and_after_uncommitted_attempt() {
    use crate::domain::{ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("decision-refusal-retry.db");
    let project = ProjectId("decision-refusal-retry".into());

    let mut store = SqliteStore::open(&db).unwrap();
    let mut restricted_req = root_request(&project.0, "Restricted task later opened", 0);
    restricted_req.labels.push("restricted".into());
    let work = store
        .create_work(&restricted_req, &crate::DevelopmentNoopRedactor)
        .unwrap();
    let mut interrupted_req = root_request(&project.0, "Task with interrupted decision attempt", 0);
    interrupted_req.labels.push("restricted".into());
    let interrupted_work = store
        .create_work(&interrupted_req, &crate::DevelopmentNoopRedactor)
        .unwrap();
    drop(store);

    let arch_cli = verbs_for(&db, &project, "architect/main", "arch-session-retry", false);
    let body = "Architectural decision retried after restriction is removed";

    // First attempt while restricted must fail AND retire its pending protocol attempt.
    let err = arch_cli
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(1),
        )
        .expect_err("restricted task must refuse portable planning decision");
    assert!(
        err.to_string().contains("restricted"),
        "expected restricted refusal, got: {err}"
    );

    let mut store = SqliteStore::open(&db).unwrap();
    let pending_rows: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = 'arch-session-retry' AND operation = 'work_update:note'",
            rusqlite::params![project.0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        pending_rows, 0,
        "refused planning decision must retire its pending protocol attempt"
    );

    // Lift restriction (bumping work.revision) and verify retrying the exact same command succeeds.
    store
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: work.revision,
                patch: WorkRevisionPatch {
                    labels: Some(Vec::new()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("architect/main"),
                idempotency_key: "unrestrict-1".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);

    let admitted = arch_cli
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(3),
        )
        .expect("retry after lifting restriction must succeed");
    let admitted_id = admitted.value["evidence"].as_str().unwrap().to_owned();

    // Another native edit followed by retry still replays the committed decision cleanly.
    let mut store = SqliteStore::open(&db).unwrap();
    let current = store.get_work_item(work.work_id).unwrap();
    store
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: current.revision,
                patch: WorkRevisionPatch {
                    title: Some("Edited title after decision committed".into()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("architect/main"),
                idempotency_key: "edit-after-admit".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);

    let replayed = arch_cli
        .note(
            &NoteInput {
                work_ref: Some(work.short_ref.clone()),
                text: body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(5),
        )
        .expect("retry after subsequent native edit must replay");
    assert_eq!(replayed.value["evidence"].as_str().unwrap(), admitted_id);

    // Interrupt the real production service path right before refusal retirement
    // so a genuine pending attempt row (real WorkProtocolIntent + WorkProtocolBasis
    // + production `decision:<hash>` key) remains uncommitted in SQLite. Then lift
    // restriction and edit the title so the basis changes; retrying the exact same
    // command must refresh that exact row's basis and complete it without creating
    // a second attempt row.
    let interrupted_body = "Decision recovered after uncommitted crash and native edit";
    crate::storage::work::session::before_refused_retirement(|| {
        panic!("simulated crash before decision refusal retirement");
    });
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = arch_cli.note(
            &NoteInput {
                work_ref: Some(interrupted_work.short_ref.clone()),
                text: interrupted_body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(6),
        );
    }));
    assert!(
        panicked.is_err(),
        "production hook should interrupt right before refusal retirement"
    );

    let mut store = SqliteStore::open(&db).unwrap();
    let pending_keys: Vec<(String, String)> = store
        .connection
        .prepare(
            "SELECT idempotency_key, basis_hash FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = 'arch-session-retry'
               AND operation = 'work_update:note' AND result_id IS NULL",
        )
        .unwrap()
        .query_map(rusqlite::params![project.0], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        pending_keys.len(),
        1,
        "interrupted decision attempt must leave exactly one pending attempt row"
    );
    let (stuck_key, stuck_basis_hash) = pending_keys[0].clone();
    assert!(
        stuck_key.starts_with("decision:"),
        "stuck key must use the production decision:<hash> key: {stuck_key}"
    );

    store
        .revise_work(
            &ReviseWorkRequest {
                work_id: interrupted_work.work_id,
                expected_revision: interrupted_work.revision,
                patch: WorkRevisionPatch {
                    title: Some("Title edited while attempt was uncommitted".into()),
                    labels: Some(Vec::new()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("architect/main"),
                idempotency_key: "edit-interrupted".into(),
                updated_at: at(7),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);

    let arch_cli_restarted =
        verbs_for(&db, &project, "architect/main", "arch-session-retry", false);
    let recovered = arch_cli_restarted
        .note(
            &NoteInput {
                work_ref: Some(interrupted_work.short_ref.clone()),
                text: interrupted_body.into(),
                status: false,
                decision: true,
                refs: Vec::new(),
            },
            at(8),
        )
        .expect("uncommitted pending decision attempt must refresh basis and commit on retry");
    let recovered_id = recovered.value["evidence"].as_str().unwrap().to_owned();
    let store = SqliteStore::open(&db).unwrap();
    let (completed_basis_hash, completed_result_id): (String, Option<String>) = store
        .connection
        .query_row(
            "SELECT basis_hash, result_id FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = 'arch-session-retry'
               AND operation = 'work_update:note' AND idempotency_key = ?2",
            rusqlite::params![project.0, &stuck_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(
        completed_basis_hash, stuck_basis_hash,
        "stuck pending row must have refreshed its basis_hash before committing"
    );
    assert!(
        completed_result_id.is_some(),
        "stuck pending row must now hold the recorded result"
    );
    let total_note_attempts: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = 'arch-session-retry'
               AND operation = 'work_update:note'",
            rusqlite::params![project.0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        total_note_attempts, 2,
        "retry must reuse the exact stuck attempt row rather than inserting a third row"
    );
    let (dec, _) = store
        .lookup_planning_decision(
            &project,
            interrupted_work.work_id,
            &ObjectId::from_stored(recovered_id).unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(dec.body, interrupted_body);
}

#[test]
fn decision_authoring_activity_query_ignores_unrelated_project_runs() {
    use crate::domain::RecordWorkPlanningDecisionRequest;
    let measure = |unrelated_runs: usize| -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join(format!("activity-cost-{unrelated_runs}.db"));
        let project = ProjectId(format!("activity-cost-{unrelated_runs}"));
        let machine = "dl560-cost";
        let profile = crate::task_sync::progress::ExportProfile {
            include_notes: false,
            origin_machine: Some(machine.into()),
        };

        let mut store = SqliteStore::open(&db).unwrap();
        let target = store
            .create_work(
                &root_request(&project.0, "Target task with one claim", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let target_now = store.get_work_item(target.work_id).unwrap();
        let _ = crate::storage::work::test_support::claim(
            &mut store,
            &target_now,
            "coder-target",
            "claim-target",
            1,
            3600,
        );
        for idx in 0..unrelated_runs {
            let other = store
                .create_work(
                    &root_request(&project.0, &format!("Unrelated task {idx}"), 0),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let other_now = store.get_work_item(other.work_id).unwrap();
            let _ = crate::storage::work::test_support::claim(
                &mut store,
                &other_now,
                &format!("coder-other-{idx}"),
                &format!("claim-other-{idx}"),
                10 + idx as i64,
                3600,
            );
        }
        let folder_head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::task_sync::progress::ExportCut {
                position: 1,
                anchor: None,
            },
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: (1 + unrelated_runs) as u64,
            task_bytes: 0,
            source: None,
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "b".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &folder_head).unwrap();
        tx.commit().unwrap();

        let target_latest = store.get_work_item(target.work_id).unwrap();
        crate::storage::work::cost::start();
        let _ = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: target.work_id,
                    expected_work_revision: target_latest.revision,
                    session_id: SessionId("architect/main".into()),
                    body: "Bounded activity budget query decision".into(),
                    actor: actor("architect/main"),
                    idempotency_key: "dec-activity-cost".into(),
                    recorded_at: at(1000),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0)
    };

    let small_steps = measure(2);
    let large_steps = measure(250);
    assert!(
        small_steps > 0,
        "budget_activity_run_events should run when target task has claims"
    );
    assert!(
        small_steps.abs_diff(large_steps) <= 30 && large_steps < 500,
        "budget_activity_run_events must not scan unrelated project runs: {small_steps} vs {large_steps}"
    );
}

#[test]
fn decision_authoring_budget_counts_local_activity_on_fresh_notes_enabled_import() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest};

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-fresh-act.db");
    let receiver_db = dir.path().join("receiver-fresh-act.db");
    let project = ProjectId("fresh-notes-activity-budget".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Fresh notes-enabled host activity budget", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let producer_profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("producer-host".into()),
    };
    let exported_initial = producer
        .export_task_sync_folder(&project, &producer_profile)
        .unwrap();
    drop(producer);

    // Fresh receiver imports the notes-enabled folder BEFORE any local export (`folder_head` stays None,
    // while `baseline::head` records `include_notes = true` and no local machine alias).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &exported_initial.tree,
        true,
        Some("origin-machine"),
        "fresh-import-notes-on",
        1,
    )
    .unwrap();
    assert!(
        crate::storage::work::task_sync::folder_head::latest_profiles_on(
            &receiver.connection,
            &project
        )
        .unwrap()
        .is_empty(),
        "fresh receiver must have no local folder_head yet"
    );
    assert!(
        crate::storage::work::task_sync::baseline::head(&receiver.connection, &project)
            .unwrap()
            .is_some_and(|head| head.include_notes),
        "fresh receiver baseline head must record include_notes = true"
    );

    // Claim and release the open task locally, creating a local activity episode that will
    // serialize on the receiver's first notes-enabled export with `--origin-machine`.
    let item = receiver.get_work_item(work.work_id).unwrap();
    let claim = receiver
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: item.revision,
                expected_run_id: item.active_run_id,
                holder: SessionId("coder-fresh".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder-fresh"),
                idempotency_key: "claim-fresh".into(),
                claimed_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item_after_claim = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: item_after_claim.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                holder: SessionId("coder-fresh".into()),
                reason: "completed handoff prep".into(),
                waiver_reason: Some("released before local edits".into()),
                actor: actor("coder-fresh"),
                idempotency_key: "release-fresh".into(),
                released_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Seed 16 setup decisions in one transaction so remaining capacity is ~30 KiB (< 64 KiB note cap),
    // then measure the exact first-export document size with the receiver's alias vs without activity.
    let item_now = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "FDEC",
            'n',
            62 * 1024,
            &actor("architect/main"),
            at(10),
        )
        .unwrap();

    // Verify the budget reserves the maximum 64-byte alias width (both map key and
    // `origin_machine` field) so enrolling a full 64-byte alias on first export still
    // fits within 1 MiB.
    let max_alias = "r".repeat(64);
    let first_export_profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some(max_alias.clone()),
    };
    let preview_doc = receiver
        .export_task_tree_with_options(&project, &first_export_profile.options())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(preview_doc.activity[&max_alias].len(), 1);
    let with_max_alias_bytes = crate::task_sync::pretty(&preview_doc).unwrap().len();
    let short_profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("origin-machine".into()),
    };
    let short_doc = receiver
        .export_task_tree_with_options(&project, &short_profile.options())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    let with_short_alias_bytes = crate::task_sync::pretty(&short_doc).unwrap().len();
    assert!(
        with_max_alias_bytes >= with_short_alias_bytes + 100,
        "64-byte alias appears twice (map key + origin_machine field): {with_short_alias_bytes} vs {with_max_alias_bytes}"
    );

    let mut probe_doc = preview_doc.clone();
    probe_doc
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("c".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/main")),
            recorded_at: at(30),
        });
    let empty_decision_overhead = crate::task_sync::pretty(&probe_doc)
        .unwrap()
        .len()
        .checked_sub(with_max_alias_bytes)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let max_body_with_max_alias = limit - with_max_alias_bytes - empty_decision_overhead;
    // Choose a body that WOULD fit under the 14-byte "origin-machine" placeholder
    // but EXCEEDS 1 MiB under a valid 64-byte alias.
    let boundary_body_len = max_body_with_max_alias + 50;
    assert!(with_short_alias_bytes + empty_decision_overhead + boundary_body_len < limit);
    assert!(with_max_alias_bytes + empty_decision_overhead + boundary_body_len > limit);

    let err = receiver
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "x".repeat(boundary_body_len),
                actor: actor("architect/main"),
                idempotency_key: "fdec-boundary-over".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("fresh notes-enabled receiver must reserve full 64-byte alias width before first export");
    assert!(
        err.to_string().contains("1048576"),
        "refusal should cite 1 MiB limit: {err}"
    );

    // A decision sized within the remaining budget succeeds and first ordinary export with a
    // full 64-byte `--origin-machine` alias fits <= 1 MiB.
    receiver
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "y".repeat(max_body_with_max_alias.saturating_sub(16)),
                actor: actor("architect/main"),
                idempotency_key: "fdec-boundary-fit".into(),
                recorded_at: at(31),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect("decision within fresh receiver budget must succeed");
    let final_export = receiver
        .export_task_tree_with_options(&project, &first_export_profile.options())
        .unwrap()
        .tree;
    let final_bytes = crate::task_sync::pretty(&final_export.tasks[0])
        .unwrap()
        .len();
    assert!(
        u64::try_from(final_bytes).unwrap() <= crate::task_sync::directory::MAX_FILE_BYTES,
        "first export with 64-byte alias on fresh notes-enabled receiver must fit <= 1 MiB, got {final_bytes}"
    );
}

#[test]
fn peer_unrestriction_import_holds_when_decisions_plus_local_activity_exceed_file_limit() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest, ReviseWorkRequest,
        WorkPlanningAuthority, WorkRevisionPatch,
    };

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-unrestrict-act.db");
    let receiver_db = dir.path().join("receiver-unrestrict-act.db");
    let project = ProjectId("unrestrict-local-activity-budget".into());
    let receiver_machine = "local-worker-alias";

    // Producer creates a restricted task and exports it.
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let mut req = root_request(&project.0, "Restricted task later unrestricted by peer", 0);
    req.labels.push("restricted".into());
    let work = producer
        .create_work(&req, &crate::DevelopmentNoopRedactor)
        .unwrap();
    let initial_tree = producer.export_task_tree(&project).unwrap();

    // Receiver imports the restricted task and enrolls a notes-off folder head with origin_machine.
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    let receiver_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(receiver_machine.into()),
    };
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        Some(receiver_machine),
        "init-restricted",
        1,
    )
    .unwrap();
    let folder_head = crate::storage::work::task_sync::folder_head::FolderHead {
        project_id: project.clone(),
        profile: receiver_profile.clone(),
        previous: None,
        reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
        cut: crate::task_sync::progress::ExportCut {
            position: 1,
            anchor: None,
        },
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: None,
        disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
            commit: "d".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = receiver.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &folder_head).unwrap();
    tx.commit().unwrap();

    // Receiver claims and releases the restricted task locally. While restricted, the activity
    // episode is suppressed from export, so receiver's pre-import export has zero activity.
    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    let claim = receiver
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: recv_item.revision,
                expected_run_id: recv_item.active_run_id,
                holder: SessionId("coder-local".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder-local"),
                idempotency_key: "claim-restricted-local".into(),
                claimed_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let recv_after_claim = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: recv_after_claim.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                holder: SessionId("coder-local".into()),
                reason: "done with restricted prep".into(),
                waiver_reason: Some("released before edits".into()),
                actor: actor("coder-local"),
                idempotency_key: "release-restricted-local".into(),
                released_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let pre_import_export = receiver
        .export_task_tree_with_options(&project, &receiver_profile.options())
        .unwrap()
        .tree;
    assert!(
        pre_import_export.tasks[0].activity.is_empty(),
        "activity stays suppressed while task is restricted"
    );

    // Producer unrestricts the task and fills decisions leaving only ~100 bytes free under 1 MiB
    // (fits on producer, which has zero activity, but exceeds 1 MiB once receiver's local activity
    // episode becomes exportable!).
    producer
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: work.revision,
                patch: WorkRevisionPatch {
                    labels: Some(Vec::new()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("architect/peer"),
                idempotency_key: "peer-unrestrict".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let prod_item = producer.get_work_item(work.work_id).unwrap();
    producer
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "PDEC",
            'p',
            62 * 1024,
            &actor("architect/peer"),
            at(10),
        )
        .unwrap();
    let prod_mid = producer.export_task_tree(&project).unwrap();
    let mid_bytes = crate::task_sync::pretty(&prod_mid.tasks[0]).unwrap().len();
    let mut probe = prod_mid.tasks[0].clone();
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("e".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/peer")),
            recorded_at: at(30),
        });
    let empty_dec_overhead = crate::task_sync::pretty(&probe)
        .unwrap()
        .len()
        .checked_sub(mid_bytes)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    // Leave only 64 bytes of slack on producer (strictly less than receiver's local activity episode!).
    let tight_body_len = limit - mid_bytes - empty_dec_overhead - 64;
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: prod_item.revision,
                session_id: SessionId("architect/peer".into()),
                body: "z".repeat(tight_body_len),
                actor: actor("architect/peer"),
                idempotency_key: "pdec-tight".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let tight_tree = producer.export_task_tree(&project).unwrap();
    assert!(
        crate::task_sync::pretty(&tight_tree.tasks[0])
            .unwrap()
            .len()
            <= limit,
        "producer export itself fits <= 1 MiB"
    );

    // Receiver attempts to import the peer unrestriction: MUST hold with `decision_size_limit`
    // because admitting it would make receiver's follow-up ordinary export exceed 1 MiB!
    let import_res = apply_tree(
        &mut receiver,
        &project,
        &tight_tree,
        false,
        Some(receiver_machine),
        "import-unrestrict-tight",
        31,
    )
    .expect("partial folder import should return a held decision_size_limit task result");
    assert!(!import_res.changed, "held task must not mutate receiver");
    assert_eq!(import_res.tasks.len(), 1);
    assert_eq!(
        import_res.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert_eq!(
        import_res.tasks[0].reason.as_deref(),
        Some("decision_size_limit")
    );
    assert!(
        import_res.tasks[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("1048576")),
        "refusal detail should cite 1 MiB limit: {:?}",
        import_res.tasks[0].detail
    );
    // Receiver's task stays restricted and exportable!
    assert!(
        crate::task_sync::notes::restricted(&receiver.get_work_item(work.work_id).unwrap().labels),
        "held peer unrestriction must leave local task restricted and exportable"
    );
    let post_hold_export = receiver
        .export_task_tree_with_options(&project, &receiver_profile.options())
        .unwrap()
        .tree;
    assert!(
        crate::task_sync::pretty(&post_hold_export.tasks[0])
            .unwrap()
            .len()
            <= limit
    );
}

#[test]
fn complete_folder_stale_basis_refusal_strips_portable_decision_bodies() {
    use crate::domain::{
        RecordWorkPlanningDecisionRequest, ReviseWorkRequest, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-stale-basis.db");
    let receiver_db = dir.path().join("receiver-stale-basis.db");
    let project = ProjectId("stale-basis-decision-strip".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Initial shared task title", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_tree = producer.export_task_tree(&project).unwrap();

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        None,
        "init-stale-basis",
        1,
    )
    .unwrap();
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    let stale_basis = receiver
        .export_task_sync_folder(&project, &profile)
        .unwrap()
        .export_basis;

    // Receiver edits the task locally AND authors an unpublished portable decision.
    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: recv_item.revision,
                patch: WorkRevisionPatch {
                    title: Some("Local divergent title edit".into()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("coder/local"),
                idempotency_key: "local-diverge-edit".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let recv_after = receiver.get_work_item(work.work_id).unwrap();
    let local_secret = "UNPUBLISHED_LOCAL_DECISION_PROSE_NEVER_PRINT_IN_REFUSAL";
    receiver
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: recv_after.revision,
                session_id: SessionId("architect/local".into()),
                body: local_secret.into(),
                actor: actor("architect/local"),
                idempotency_key: "local-secret-dec".into(),
                recorded_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Producer makes a divergent edit AND adds a remote portable decision.
    producer
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: work.revision,
                patch: WorkRevisionPatch {
                    title: Some("Remote divergent title edit".into()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("coder/remote"),
                idempotency_key: "remote-diverge-edit".into(),
                updated_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let prod_after = producer.get_work_item(work.work_id).unwrap();
    let remote_secret = "INCOMING_REMOTE_DECISION_PROSE_NEVER_PRINT_IN_REFUSAL";
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: prod_after.revision,
                session_id: SessionId("architect/remote".into()),
                body: remote_secret.into(),
                actor: actor("architect/remote"),
                idempotency_key: "remote-secret-dec".into(),
                recorded_at: at(5),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let incoming_tree = producer.export_task_tree(&project).unwrap();

    // Complete-folder import with stale basis refuses AND must strip both local and incoming
    // portable decision bodies from the refusal error message.
    let err = receiver
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project,
                actor: &actor("importer"),
                tree: &incoming_tree,
                export_basis: &stale_basis,
                profile: &profile,
                complete: true,
                now: at(6),
            },
            "stale-basis-import",
        )
        .expect_err("stale basis with divergent local edit must refuse");
    let msg = err.to_string();
    assert!(
        msg.contains("refuses a locally changed planning inventory"),
        "expected stale-basis planning refusal, got: {msg}"
    );
    assert!(
        msg.contains(&work.work_id.0.to_string()),
        "refusal should still identify the conflicting task id: {msg}"
    );
    assert!(
        !msg.contains(local_secret),
        "stale-basis refusal must never print unpublished local decision prose: {msg}"
    );
    assert!(
        !msg.contains(remote_secret),
        "stale-basis refusal must never print incoming remote decision prose: {msg}"
    );
    assert!(
        !msg.contains("Local divergent title edit") && !msg.contains("Remote divergent title edit"),
        "stale-basis refusal for decision-bearing task must emit metadata only without task titles: {msg}"
    );
    assert!(
        msg.contains("\"operands_omitted\":\"metadata_only\""),
        "stale-basis refusal must mark operands omitted: {msg}"
    );
}

#[test]
fn notes_off_host_without_alias_reserves_max_alias_width_for_local_activity() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notes-off-unaliased-act.db");
    let project = ProjectId("notes-off-unaliased-activity-budget".into());

    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(&project.0, "Notes-off host without alias yet", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    // Record a notes-off folder head with NO origin_machine enrolled yet.
    let unaliased_profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    let folder_head = crate::storage::work::task_sync::folder_head::FolderHead {
        project_id: project.clone(),
        profile: unaliased_profile.clone(),
        previous: None,
        reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
        cut: crate::task_sync::progress::ExportCut {
            position: 1,
            anchor: None,
        },
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: None,
        disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
            commit: "f".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &folder_head).unwrap();
    tx.commit().unwrap();

    // Claim and release the open task locally.
    let item = store.get_work_item(work.work_id).unwrap();
    let claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: item.revision,
                expected_run_id: item.active_run_id,
                holder: SessionId("coder-no-alias".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder-no-alias"),
                idempotency_key: "claim-no-alias".into(),
                claimed_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item_after_claim = store.get_work_item(work.work_id).unwrap();
    store
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: item_after_claim.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                holder: SessionId("coder-no-alias".into()),
                reason: "done preparing".into(),
                waiver_reason: Some("released before edits".into()),
                actor: actor("coder-no-alias"),
                idempotency_key: "release-no-alias".into(),
                released_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let item_now = store.get_work_item(work.work_id).unwrap();
    store
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "QDEC",
            'q',
            62 * 1024,
            &actor("architect/main"),
            at(10),
        )
        .unwrap();

    let max_alias = "a".repeat(64);
    let aliased_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(max_alias.clone()),
    };
    let with_activity_doc = store
        .export_task_tree_with_options(&project, &aliased_profile.options())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(with_activity_doc.activity[&max_alias].len(), 1);
    let with_activity_bytes = crate::task_sync::pretty(&with_activity_doc).unwrap().len();
    let unaliased_doc = store
        .export_task_tree_with_options(&project, &unaliased_profile.options())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    assert!(unaliased_doc.activity.is_empty());
    let without_activity_bytes = crate::task_sync::pretty(&unaliased_doc).unwrap().len();
    let activity_overhead = with_activity_bytes
        .checked_sub(without_activity_bytes)
        .unwrap();
    assert!(activity_overhead >= 250);

    let mut probe = with_activity_doc.clone();
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("d".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/main")),
            recorded_at: at(30),
        });
    let empty_dec_overhead = crate::task_sync::pretty(&probe)
        .unwrap()
        .len()
        .checked_sub(with_activity_bytes)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let max_body_with_activity = limit - with_activity_bytes - empty_dec_overhead;
    let boundary_body_len = max_body_with_activity + activity_overhead / 2;
    assert!(without_activity_bytes + empty_dec_overhead + boundary_body_len < limit);
    assert!(with_activity_bytes + empty_dec_overhead + boundary_body_len > limit);

    let err = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "x".repeat(boundary_body_len),
                actor: actor("architect/main"),
                idempotency_key: "qdec-boundary-over".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err(
            "notes-off host without alias must still reserve max alias width for local activity",
        );
    assert!(
        err.to_string().contains("1048576"),
        "refusal should cite 1 MiB limit: {err}"
    );

    // Slightly smaller decision succeeds and exports cleanly even when host later enrolls a 64-byte alias.
    store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: item_now.revision,
                session_id: SessionId("architect/main".into()),
                body: "y".repeat(max_body_with_activity.saturating_sub(16)),
                actor: actor("architect/main"),
                idempotency_key: "qdec-boundary-fit".into(),
                recorded_at: at(31),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect("decision within remaining budget must succeed");
    let final_export = store
        .export_task_tree_with_options(&project, &aliased_profile.options())
        .unwrap()
        .tree;
    assert!(
        u64::try_from(
            crate::task_sync::pretty(&final_export.tasks[0])
                .unwrap()
                .len()
        )
        .unwrap()
            <= crate::task_sync::directory::MAX_FILE_BYTES
    );
}

#[test]
fn preserve_planning_shared_history_import_budgets_local_governing_fields() {
    use crate::domain::{
        RecordWorkPlanningDecisionRequest, ReviseWorkRequest, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-preserve-plan.db");
    let receiver_db = dir.path().join("receiver-preserve-plan.db");
    let project = ProjectId("preserve-planning-budget".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Short agreed title", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_tree = producer.export_task_tree(&project).unwrap();

    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        None,
        "init-preserve-plan",
        1,
    )
    .unwrap();

    // Receiver gives the held task a much longer local title (+600 bytes over the agreed title).
    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    let long_local_title = format!("Long local planning title {}", "L".repeat(600));
    receiver
        .revise_work(
            &ReviseWorkRequest {
                work_id: work.work_id,
                expected_revision: recv_item.revision,
                patch: WorkRevisionPatch {
                    title: Some(long_local_title),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("coder/local"),
                idempotency_key: "local-long-title".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Producer fills decisions leaving ~200 bytes under 1 MiB against the SHORT agreed title
    // (valid on producer, but +600 bytes over 1 MiB once combined with receiver's preserved local title!).
    producer
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "SDEC",
            's',
            62 * 1024,
            &actor("architect/peer"),
            at(10),
        )
        .unwrap();
    let prod_mid = producer.export_task_tree(&project).unwrap();
    let mid_bytes = crate::task_sync::pretty(&prod_mid.tasks[0]).unwrap().len();
    let mut probe = prod_mid.tasks[0].clone();
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("b".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/peer")),
            recorded_at: at(30),
        });
    let empty_dec_overhead = crate::task_sync::pretty(&probe)
        .unwrap()
        .len()
        .checked_sub(mid_bytes)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let tight_body_len = limit - mid_bytes - empty_dec_overhead - 200;
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect/peer".into()),
                body: "t".repeat(tight_body_len),
                actor: actor("architect/peer"),
                idempotency_key: "sdec-tight".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let incoming_doc = producer
        .export_task_tree(&project)
        .unwrap()
        .tasks
        .into_iter()
        .next()
        .unwrap();
    assert!(
        crate::task_sync::pretty(&incoming_doc).unwrap().len() <= limit,
        "incoming doc fits against short agreed title"
    );

    let local_doc = receiver
        .export_task_tree(&project)
        .unwrap()
        .tasks
        .into_iter()
        .next()
        .unwrap();
    let recv_latest = receiver.get_work_item(work.work_id).unwrap();
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };

    // Without preserve_planning (governing = None), incoming fits.
    receiver
        .work_read_snapshot(|s| {
            crate::storage::work::task_sync::with_origin_scope(&s.connection, || {
                crate::storage::work::task_sync::shared::validate_prospective_decision_budget(
                    &s.connection,
                    &recv_latest,
                    &incoming_doc,
                    None,
                    &profile,
                )
            })
        })
        .expect("against short incoming title alone, budget fits");

    // With preserve_planning (governing = Some(&local_doc)), budget MUST refuse with decision_size_limit!
    let err = receiver
        .work_read_snapshot(|s| {
            crate::storage::work::task_sync::with_origin_scope(&s.connection, || {
                crate::storage::work::task_sync::shared::validate_prospective_decision_budget(
                    &s.connection,
                    &recv_latest,
                    &incoming_doc,
                    Some(&local_doc),
                    &profile,
                )
            })
        })
        .expect_err(
            "preserve_planning must budget preserved local governing fields + incoming decisions",
        );
    let msg = err.to_string();
    assert!(
        msg.contains("decision_size_limit") && msg.contains("1048576"),
        "expected decision_size_limit citing 1 MiB, got: {msg}"
    );
}

#[test]
fn validate_identities_decodes_origin_decision_witness_once_for_many_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer.db");
    let receiver_db = dir.path().join("receiver.db");
    let project = ProjectId("origin-witness-once".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task with 12 origin-only decisions", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    for idx in 0..12 {
        let _ = record_decision(
            &mut producer,
            &project,
            work.work_id,
            &format!("Origin decision #{idx} verified without repeated JSON parsing"),
            "architect/main",
            &format!("orig-k-{idx}"),
            1 + idx,
        );
    }
    let tree1 = producer.export_task_tree(&project).unwrap();
    assert_eq!(tree1.tasks[0].decisions.len(), 12);

    // Selectively import via `import_task_tree` (ImportOrigin only, ZERO first-admission rows).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    receiver
        .import_task_tree(&project, &actor("importer"), &tree1, false, at(20))
        .unwrap();
    let admission_rows: i64 = receiver
        .connection
        .query_row(
            "SELECT count(*) FROM work_task_sync_note_first_admissions WHERE project_id = ?1 AND work_id = ?2",
            rusqlite::params![project.0, work.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(admission_rows, 0);

    // Producer adds a 13th decision; receiver receives an ordinary folder update.
    let _ = record_decision(
        &mut producer,
        &project,
        work.work_id,
        "Late 13th decision triggering validate_identities across all 12 origin decisions",
        "architect/main",
        "orig-k-12",
        30,
    );
    let tree2 = producer.export_task_tree(&project).unwrap();
    assert_eq!(tree2.tasks[0].decisions.len(), 13);
    drop(producer);

    crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES.with(|c| c.set(0));
    apply_tree(
        &mut receiver,
        &project,
        &tree2,
        false,
        None,
        "apply-k13",
        31,
    )
    .unwrap();
    let decodes = crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES
        .with(std::cell::Cell::get);
    assert_eq!(
        decodes, 1,
        "validate_identities must decode the origin witness TaskDocument once total for all 12 origin decisions, got {decodes}"
    );
}

#[test]
fn decision_authoring_and_import_stay_constant_across_same_claim_checkpoints() {
    use crate::domain::{
        CheckpointWorkRequest, ClaimWorkRequest, RecordWorkPlanningDecisionRequest,
        ReleaseWorkRequest,
    };

    let measure = |checkpoints: usize, release: bool| -> (u64, usize, u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join(format!("checkpoint-cost-{checkpoints}-{release}.db"));
        let project = ProjectId(format!("checkpoint-cost-{checkpoints}-{release}"));

        let mut store = SqliteStore::open(&db).unwrap();
        let work = store
            .create_work(
                &root_request(&project.0, "Single claim with many checkpoints", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let item = store.get_work_item(work.work_id).unwrap();
        let claim = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_work_revision: item.revision,
                    expected_run_id: item.active_run_id,
                    holder: SessionId("coder-cp".into()),
                    ttl_seconds: 86_400,
                    recovery_reason: None,
                    actor: actor("coder-cp"),
                    idempotency_key: "claim-cp".into(),
                    claimed_at: at(1),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for idx in 0..checkpoints {
            let latest = store.get_work_item(work.work_id).unwrap();
            store
                .checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: latest.revision,
                        holder: SessionId("coder-cp".into()),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        summary: format!("progress checkpoint #{idx}"),
                        evidence: Some(Vec::new()),
                        actor: actor("coder-cp"),
                        idempotency_key: format!("cp-{idx}"),
                        checkpointed_at: at(2 + idx as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        if release {
            let latest = store.get_work_item(work.work_id).unwrap();
            store
                .release_work(
                    &ReleaseWorkRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: latest.revision,
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        holder: SessionId("coder-cp".into()),
                        reason: "done checkpointing".into(),
                        waiver_reason: Some("released after checkpoints".into()),
                        actor: actor("coder-cp"),
                        idempotency_key: "release-cp".into(),
                        released_at: at(1000),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Measure decision authoring SQLite VM steps and WorkEvent decodes.
        let item_now = store.get_work_item(work.work_id).unwrap();
        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let _ = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: item_now.revision,
                    session_id: SessionId("architect/main".into()),
                    body: "Decision authored after many holder checkpoints".into(),
                    actor: actor("architect/main"),
                    idempotency_key: "dec-after-checkpoints".into(),
                    recorded_at: at(1001),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let author_cost = crate::storage::work::cost::finish();
        let author_steps = author_cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        let author_decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);

        // Measure late decision import budget SQLite VM steps and WorkEvent decodes.
        let mut incoming_doc = store
            .export_task_tree(&project)
            .unwrap()
            .tasks
            .into_iter()
            .next()
            .unwrap();
        incoming_doc
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: ObjectId::from_stored("9".repeat(64)).unwrap(),
                body: "Late incoming peer decision".into(),
                author: crate::task_sync::SharedActor::from_actor(&actor("architect/peer")),
                recorded_at: at(1002),
            });
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .work_read_snapshot(|s| {
                crate::storage::work::task_sync::with_origin_scope(&s.connection, || {
                    crate::storage::work::task_sync::shared::validate_prospective_decision_budget(
                        &s.connection,
                        &item_now,
                        &incoming_doc,
                        None,
                        &profile,
                    )
                })
            })
            .unwrap();
        let import_cost = crate::storage::work::cost::finish();
        let import_steps = import_cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        let import_decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);

        (author_steps, author_decodes, import_steps, import_decodes)
    };

    for (release, expected_decodes) in [(false, 1_usize), (true, 2_usize)] {
        let (small_a_steps, small_a_dec, small_i_steps, small_i_dec) = measure(2, release);
        let (large_a_steps, large_a_dec, large_i_steps, large_i_dec) = measure(200, release);
        assert_eq!(small_a_dec, expected_decodes);
        assert_eq!(large_a_dec, expected_decodes);
        assert_eq!(small_i_dec, expected_decodes);
        assert_eq!(large_i_dec, expected_decodes);
        if !release {
            assert!(
                small_a_steps.abs_diff(large_a_steps) <= 30 && large_a_steps < 350,
                "active claim authoring SQL must stay constant across 2 vs 200 checkpoints: {small_a_steps} vs {large_a_steps}"
            );
            assert!(
                small_i_steps.abs_diff(large_i_steps) <= 30 && large_i_steps < 350,
                "active claim import SQL must stay constant across 2 vs 200 checkpoints: {small_i_steps} vs {large_i_steps}"
            );
        } else {
            // Released fence 2 bisects positions in O(log N) instead of scanning all 200 checkpoints.
            assert!(
                large_a_steps < 900 && large_i_steps < 900,
                "released claim budget SQL must stay O(log N) across 2 vs 200 checkpoints: author {small_a_steps} vs {large_a_steps}, import {small_i_steps} vs {large_i_steps}"
            );
        }
    }
}

#[test]
fn decision_budget_stays_bounded_across_claim_renewals_and_post_handoff_checkpoints() {
    use crate::domain::{
        AcceptWorkHandoffRequest, CheckpointWorkRequest, ClaimWorkRequest, OfferWorkHandoffRequest,
        RecordWorkPlanningDecisionRequest,
    };

    // Part 1: live claim with 2 vs 200 renewals (`work_runs.state = 'claimed'`, fence = 1).
    let measure_renewals = |renewals: usize| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("renewals-{renewals}.db"));
        let project = ProjectId(format!("renewals-{renewals}"));
        let mut store = SqliteStore::open(&db).unwrap();
        let work = store
            .create_work(
                &root_request(&project.0, "Live claimed task with many renewals", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let item = store.get_work_item(work.work_id).unwrap();
        let _claim = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_work_revision: item.revision,
                    expected_run_id: item.active_run_id,
                    holder: SessionId("coder-renew".into()),
                    ttl_seconds: 86_400,
                    recovery_reason: None,
                    actor: actor("coder-renew"),
                    idempotency_key: "claim-init".into(),
                    claimed_at: at(1),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for idx in 0..renewals {
            let latest = store.get_work_item(work.work_id).unwrap();
            let _ = store
                .claim_work(
                    &ClaimWorkRequest {
                        work_id: work.work_id,
                        expected_work_revision: latest.revision,
                        expected_run_id: latest.active_run_id,
                        holder: SessionId("coder-renew".into()),
                        ttl_seconds: 86_400,
                        recovery_reason: None,
                        actor: actor("coder-renew"),
                        idempotency_key: format!("renew-{idx}"),
                        claimed_at: at(2 + idx as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        let run_state: String = store
            .connection
            .query_row(
                "SELECT state FROM work_runs WHERE work_id = ?1",
                [work.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            run_state, "claimed",
            "fresh renewed claim stays in state 'claimed'"
        );

        let item_now = store.get_work_item(work.work_id).unwrap();
        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let _ = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: item_now.revision,
                    session_id: SessionId("architect/main".into()),
                    body: "Decision authored during renewed claim".into(),
                    actor: actor("architect/main"),
                    idempotency_key: "dec-renewed".into(),
                    recorded_at: at(1000),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        let steps = cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        let decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);
        (steps, decodes)
    };

    let (small_r_steps, small_r_dec) = measure_renewals(2);
    let (large_r_steps, large_r_dec) = measure_renewals(200);
    assert_eq!(small_r_dec, 1);
    assert_eq!(large_r_dec, 1);
    assert!(
        small_r_steps.abs_diff(large_r_steps) <= 30 && large_r_steps < 300,
        "renewed live claim must stay constant across 2 vs 200 renewals: {small_r_steps} vs {large_r_steps}"
    );

    // Part 2: ordinary handoff followed by 2 vs 200 checkpoints on the successor claim.
    let measure_handoff = |checkpoints: usize| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("handoff-cp-{checkpoints}.db"));
        let project = ProjectId(format!("handoff-cp-{checkpoints}"));
        let mut store = SqliteStore::open(&db).unwrap();
        let work = store
            .create_work(
                &root_request(&project.0, "Handed-off task with many checkpoints", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let item = store.get_work_item(work.work_id).unwrap();
        let claim1 = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_work_revision: item.revision,
                    expected_run_id: item.active_run_id,
                    holder: SessionId("coder-1".into()),
                    ttl_seconds: 86_400,
                    recovery_reason: None,
                    actor: actor("coder-1"),
                    idempotency_key: "claim-1".into(),
                    claimed_at: at(1),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let item1 = store.get_work_item(work.work_id).unwrap();
        let offer = store
            .offer_work_handoff(
                &OfferWorkHandoffRequest {
                    work_id: work.work_id,
                    run_id: claim1.run_id,
                    expected_work_revision: item1.revision,
                    claim_id: claim1.claim_id,
                    claim_fence: claim1.fence,
                    from: SessionId("coder-1".into()),
                    to: SessionId("coder-2".into()),
                    ttl_seconds: 86_400,
                    checkpoint_summary: "handoff to coder-2".into(),
                    actor: actor("coder-1"),
                    idempotency_key: "offer-1".into(),
                    offered_at: at(2),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let claim2 = store
            .accept_work_handoff(
                &AcceptWorkHandoffRequest {
                    work_id: work.work_id,
                    offer_id: offer.offer_id,
                    to: SessionId("coder-2".into()),
                    actor: actor("coder-2"),
                    idempotency_key: "accept-1".into(),
                    accepted_at: at(3),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for idx in 0..checkpoints {
            let latest = store.get_work_item(work.work_id).unwrap();
            store
                .checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id: work.work_id,
                        run_id: claim2.run_id,
                        expected_work_revision: latest.revision,
                        holder: SessionId("coder-2".into()),
                        claim_id: claim2.claim_id,
                        claim_fence: claim2.fence,
                        summary: format!("post-handoff checkpoint #{idx}"),
                        evidence: Some(Vec::new()),
                        actor: actor("coder-2"),
                        idempotency_key: format!("hcp-{idx}"),
                        checkpointed_at: at(4 + idx as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        let item_now = store.get_work_item(work.work_id).unwrap();
        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let _ = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: item_now.revision,
                    session_id: SessionId("architect/main".into()),
                    body: "Decision authored after handoff and many checkpoints".into(),
                    actor: actor("architect/main"),
                    idempotency_key: "dec-post-handoff".into(),
                    recorded_at: at(1000),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        let steps = cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|s| s["vm_steps"].as_u64())
            .unwrap_or(0);
        let decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);
        (steps, decodes)
    };

    let (small_h_steps, small_h_dec) = measure_handoff(2);
    let (large_h_steps, large_h_dec) = measure_handoff(200);
    assert_eq!(small_h_dec, 2);
    assert_eq!(large_h_dec, 2);
    assert!(
        large_h_steps < 900,
        "post-handoff checkpoints must stay O(log N) via fence bisection (not 3,600+ full scan): {small_h_steps} vs {large_h_steps}"
    );
}

#[test]
fn decision_budget_activity_matches_full_replay_after_release_then_dispose() {
    use crate::domain::{
        ClaimWorkRequest, DisposeWorkRequest, ReleaseWorkRequest, WorkDisposition,
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("release-dispose.db");
    let project = ProjectId("release-dispose".into());
    let machine = "parity-host";
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(machine.into()),
    };

    let mut store = SqliteStore::open(&db).unwrap();
    let work = store
        .create_work(
            &root_request(&project.0, "Claimed, released, then cancelled", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item0 = store.get_work_item(work.work_id).unwrap();
    let claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: item0.revision,
                expected_run_id: item0.active_run_id,
                holder: SessionId("coder-1".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder-1"),
                idempotency_key: "claim-rdr".into(),
                claimed_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item1 = store.get_work_item(work.work_id).unwrap();
    store
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: item1.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                holder: SessionId("coder-1".into()),
                reason: "releasing before cancel".into(),
                waiver_reason: Some("no edits".into()),
                actor: actor("coder-1"),
                idempotency_key: "release-rdr".into(),
                released_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item2 = store.get_work_item(work.work_id).unwrap();
    store
        .dispose_work(
            &DisposeWorkRequest {
                work_id: work.work_id,
                expected_work_revision: item2.revision,
                disposition: WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "cancelled after release".into(),
                actor: actor("architect/main"),
                idempotency_key: "dispose-rdr".into(),
                disposed_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree;
    let item_now = store.get_work_item(work.work_id).unwrap();
    let budget_activity = store
        .work_read_snapshot(|s| {
            crate::storage::work::task_sync::with_origin_scope(&s.connection, || {
                crate::storage::work::task_sync::shared::capture_activity_for_budget(
                    &s.connection,
                    &item_now,
                    Some(machine),
                )
            })
        })
        .unwrap();
    assert_eq!(
        budget_activity, exported.tasks[0].activity,
        "budget activity must preserve Released episode (not later Disposed) after release -> dispose"
    );
    let notice = budget_activity[machine].values().next().unwrap();
    assert_eq!(
        notice.state,
        crate::task_sync::activity::ActivityState::Released
    );
}

#[test]
fn overlapping_same_session_decision_retries_with_distinct_timestamps_replay_without_conflict() {
    use crate::domain::RecordWorkPlanningDecisionRequest;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("overlap-retry.db");
    let project = ProjectId("overlap-decision-retry".into());

    let mut setup = SqliteStore::open(&db).unwrap();
    let work = setup
        .create_work(
            &root_request(&project.0, "Concurrent same-session decision retry", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(setup);

    // Two independent connections racing with the same stable core idempotency key
    // and distinct `recorded_at` timestamps (as happens when two overlapping processes
    // both pass the pre-commit protocol read before either core transaction commits).
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let body = "Exact architectural decision committed under concurrent same-session retries";
    let key = "decision-overlap-core-key";

    let spawn_caller = |db_path: std::path::PathBuf,
                        project: ProjectId,
                        work_id: WorkId,
                        rev: i64,
                        ts: i64,
                        barrier: std::sync::Arc<std::sync::Barrier>| {
        std::thread::spawn(move || {
            let mut conn = SqliteStore::open(&db_path).unwrap();
            barrier.wait();
            conn.record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project,
                    work_id,
                    expected_work_revision: rev,
                    session_id: SessionId("architect/main".into()),
                    body: body.into(),
                    actor: actor("architect/main"),
                    idempotency_key: key.into(),
                    recorded_at: at(ts),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .expect("overlapping retry with different recorded_at must replay without conflict")
        })
    };

    let t1 = spawn_caller(
        db.clone(),
        project.clone(),
        work.work_id,
        work.revision,
        10,
        barrier.clone(),
    );
    let t2 = spawn_caller(
        db.clone(),
        project.clone(),
        work.work_id,
        work.revision,
        25,
        barrier,
    );
    let cap1 = t1.join().unwrap();
    let cap2 = t2.join().unwrap();
    assert_eq!(cap1.evidence, cap2.evidence);

    let store = SqliteStore::open(&db).unwrap();
    let count: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM work_feed_entries WHERE feed_kind = 'work_planning_decision' AND feed_id = ?1",
            [work.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 1,
        "overlapping retries must commit exactly one decision"
    );
    let (dec, _) = store
        .lookup_planning_decision(&project, work.work_id, &cap1.evidence)
        .unwrap()
        .unwrap();
    assert!(
        dec.recorded_at == at(10) || dec.recorded_at == at(25),
        "committed decision keeps the winning writer's timestamp"
    );
    assert_eq!(dec.body, body);
}

#[test]
fn unaliased_budget_reserves_distinct_bucket_when_peer_uses_fallback_alias() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest};

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-fallback-collision.db");
    let receiver_db = dir.path().join("receiver-fallback-collision.db");
    let project = ProjectId("fallback-alias-bucket-collision".into());
    let peer_fallback_alias =
        crate::storage::work::task_sync::shared::MAX_BUDGET_MACHINE_ALIAS.to_owned();
    let peer_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(peer_fallback_alias.clone()),
    };

    // Producer uses the exact 64-byte fallback alias and creates a peer activity episode on the task.
    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task whose peer alias equals fallback alias", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let prod_item0 = producer.get_work_item(work.work_id).unwrap();
    let prod_claim = producer
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: prod_item0.revision,
                expected_run_id: prod_item0.active_run_id,
                holder: SessionId("peer-coder".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("peer-coder"),
                idempotency_key: "peer-claim".into(),
                claimed_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let prod_item1 = producer.get_work_item(work.work_id).unwrap();
    producer
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: prod_claim.run_id,
                expected_work_revision: prod_item1.revision,
                claim_id: prod_claim.claim_id,
                claim_fence: prod_claim.fence,
                holder: SessionId("peer-coder".into()),
                reason: "peer done".into(),
                waiver_reason: Some("no edits".into()),
                actor: actor("peer-coder"),
                idempotency_key: "peer-release".into(),
                released_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_tree = producer
        .export_task_tree_with_options(&project, &peer_profile.options())
        .unwrap()
        .tree;
    assert_eq!(
        initial_tree.tasks[0].activity[&peer_fallback_alias].len(),
        1
    );

    // Unaliased receiver imports the task, then claims and releases locally.
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        None,
        "init-peer-fallback",
        3,
    )
    .unwrap();
    let recv_item0 = receiver.get_work_item(work.work_id).unwrap();
    let recv_claim = receiver
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: recv_item0.revision,
                expected_run_id: recv_item0.active_run_id,
                holder: SessionId("local-coder".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("local-coder"),
                idempotency_key: "local-claim".into(),
                claimed_at: at(4),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let recv_item1 = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: recv_claim.run_id,
                expected_work_revision: recv_item1.revision,
                claim_id: recv_claim.claim_id,
                claim_fence: recv_claim.fence,
                holder: SessionId("local-coder".into()),
                reason: "local done".into(),
                waiver_reason: Some("no edits".into()),
                actor: actor("local-coder"),
                idempotency_key: "local-release".into(),
                released_at: at(5),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Measure exact JSON difference between sharing the peer's bucket vs opening a distinct
    // 64-byte local alias bucket (`"z".repeat(64)`).
    let distinct_local_alias = "z".repeat(64);
    let distinct_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(distinct_local_alias),
    };
    let same_bucket_len = crate::task_sync::pretty(
        &receiver
            .export_task_tree_with_options(&project, &peer_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    let distinct_bucket_len = crate::task_sync::pretty(
        &receiver
            .export_task_tree_with_options(&project, &distinct_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    let extra_bucket_overhead = distinct_bucket_len
        .checked_sub(same_bucket_len)
        .expect("distinct 64-byte local alias bucket must require extra JSON map key + wrapper");
    assert!(
        extra_bucket_overhead >= 70,
        "distinct 64-byte bucket wrapper should add >= 70 bytes, got {extra_bucket_overhead}"
    );

    // Producer adds decisions strictly between the same-bucket cap and the distinct-bucket cap.
    let prod_latest = producer.get_work_item(work.work_id).unwrap();
    producer
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "VDEC",
            'v',
            62 * 1024,
            &actor("architect/peer"),
            at(10),
        )
        .unwrap();
    let prod_mid = producer
        .export_task_tree_with_options(&project, &peer_profile.options())
        .unwrap()
        .tree;
    let prod_mid_len = crate::task_sync::pretty(&prod_mid.tasks[0]).unwrap().len();
    let recv_peer_only_len = crate::task_sync::pretty(&initial_tree.tasks[0])
        .unwrap()
        .len();
    let same_act_delta = same_bucket_len - recv_peer_only_len;
    let distinct_act_delta = distinct_bucket_len - recv_peer_only_len;
    let mut probe = prod_mid.tasks[0].clone();
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("5".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/peer")),
            recorded_at: at(30),
        });
    let empty_dec_overhead = crate::task_sync::pretty(&probe)
        .unwrap()
        .len()
        .checked_sub(prod_mid_len)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let body_len =
        limit - prod_mid_len - empty_dec_overhead - (same_act_delta + distinct_act_delta) / 2;
    assert!(prod_mid_len + empty_dec_overhead + body_len + same_act_delta < limit);
    assert!(prod_mid_len + empty_dec_overhead + body_len + distinct_act_delta > limit);
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: prod_latest.revision,
                session_id: SessionId("architect/peer".into()),
                body: "u".repeat(body_len),
                actor: actor("architect/peer"),
                idempotency_key: "vdec-bucket-boundary".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let incoming_tree = producer
        .export_task_tree_with_options(&project, &peer_profile.options())
        .unwrap()
        .tree;

    // Unaliased receiver MUST hold with `decision_size_limit` because its distinct 64-byte local
    // alias bucket would overflow 1 MiB on first aliased export!
    let import_res = apply_tree(
        &mut receiver,
        &project,
        &incoming_tree,
        false,
        None,
        "import-distinct-bucket-hold",
        31,
    )
    .expect("import should return held decision_size_limit result");
    assert!(!import_res.changed);
    assert_eq!(import_res.tasks.len(), 1);
    assert_eq!(
        import_res.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert_eq!(
        import_res.tasks[0].reason.as_deref(),
        Some("decision_size_limit")
    );
}

#[test]
fn decision_only_incremental_import_avoids_replaying_planning_revision_history() {
    use crate::domain::{
        RecordWorkPlanningDecisionRequest, ReviseWorkRequest, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let measure = |revisions: usize| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let producer_db = dir.path().join(format!("prod-rev-{revisions}.db"));
        let receiver_db = dir.path().join(format!("recv-rev-{revisions}.db"));
        let project = ProjectId(format!("rev-cost-{revisions}"));

        let mut producer = SqliteStore::open(&producer_db).unwrap();
        let work = producer
            .create_work(
                &root_request(&project.0, "Unclaimed task with many revisions", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let initial_tree = producer.export_task_tree(&project).unwrap();

        let mut receiver = SqliteStore::open(&receiver_db).unwrap();
        apply_tree(
            &mut receiver,
            &project,
            &initial_tree,
            false,
            None,
            "init-rev-cost",
            1,
        )
        .unwrap();
        // Record many ordinary planning revisions on both sides (matching final title so
        // the incoming update is a pure late decision change on a task with deep history).
        for idx in 0..revisions {
            let title = format!("Planning revision #{idx}");
            let p_item = producer.get_work_item(work.work_id).unwrap();
            producer
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: p_item.revision,
                        patch: WorkRevisionPatch {
                            title: Some(title.clone()),
                            ..Default::default()
                        },
                        authority: WorkPlanningAuthority::Project,
                        actor: actor("architect/main"),
                        idempotency_key: format!("prev-{idx}"),
                        updated_at: at(10 + idx as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let r_item = receiver.get_work_item(work.work_id).unwrap();
            receiver
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: r_item.revision,
                        patch: WorkRevisionPatch {
                            title: Some(title),
                            ..Default::default()
                        },
                        authority: WorkPlanningAuthority::Project,
                        actor: actor("architect/main"),
                        idempotency_key: format!("rrev-{idx}"),
                        updated_at: at(10 + idx as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        // Bring receiver's baseline up to the agreed revision before the late decision arrives.
        let agreed_tree = producer.export_task_tree(&project).unwrap();
        apply_tree(
            &mut receiver,
            &project,
            &agreed_tree,
            false,
            None,
            "sync-agreed-revs",
            500,
        )
        .unwrap();
        // Also author a local native decision on receiver so decision-only recapture path runs.
        let r_latest = receiver.get_work_item(work.work_id).unwrap();
        receiver
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: r_latest.revision,
                    session_id: SessionId("architect/local".into()),
                    body: "Local native decision present during late peer decision import".into(),
                    actor: actor("architect/local"),
                    idempotency_key: "local-nat-dec".into(),
                    recorded_at: at(501),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        // Producer adds a late peer decision.
        let p_latest = producer.get_work_item(work.work_id).unwrap();
        let peer_dec = producer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: p_latest.revision,
                    session_id: SessionId("architect/peer".into()),
                    body: "Late peer decision admitted without replaying planning revisions".into(),
                    actor: actor("architect/peer"),
                    idempotency_key: "peer-late-dec".into(),
                    recorded_at: at(502),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_doc = producer
            .export_task_tree(&project)
            .unwrap()
            .tasks
            .into_iter()
            .next()
            .unwrap();

        // Enroll a notes-off folder head on receiver and invoke the real incremental delta import.
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        let mut head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &receiver.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = receiver.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();
        head.previous = Some(head_id.clone());

        let changes = std::collections::BTreeMap::from([(work.work_id, Some(late_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let trace = crate::storage::work::cost::sqlite::start();
        let _outcome = receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &profile,
                    head: &head_id,
                    incoming: crate::storage::work::task_sync::folder_head::FolderSource {
                        commit: "b".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(503),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let work_cost = crate::storage::work::cost::finish();
        let event_decodes = work_cost["total"]["work_event_decodes"]
            .as_u64()
            .unwrap_or(0);
        let recaptures = crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES
            .with(std::cell::Cell::get);
        assert_eq!(
            event_decodes, 0,
            "decision-only incremental import on unclaimed task must decode zero work events"
        );

        // Verify the late peer decision was admitted and is retrievable by original ID.
        let (found, _) = receiver
            .lookup_planning_decision(&project, work.work_id, &peer_dec.evidence)
            .unwrap()
            .expect("late peer decision must be admitted by incremental delta import");
        assert_eq!(
            found.body,
            "Late peer decision admitted without replaying planning revisions"
        );
        (sqlite_cost.total.vm_steps, recaptures)
    };

    let (small_steps, small_recaptures) = measure(2);
    let (large_steps, large_recaptures) = measure(120);
    assert_eq!(
        small_recaptures, 0,
        "decision-only incremental import must not run full capture_on recapture"
    );
    assert_eq!(
        large_recaptures, 0,
        "decision-only incremental import must not run full capture_on recapture"
    );
    assert!(
        small_steps.abs_diff(large_steps) <= 600,
        "decision-only incremental import total SQLite work must not scale with 120 planning revisions: {small_steps} vs {large_steps}"
    );
}

#[test]
fn import_reserves_max_alias_width_when_local_alias_unset_despite_short_peer_rendering_alias() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest};

    let dir = tempfile::tempdir().unwrap();
    let producer_db = dir.path().join("producer-short-peer-alias.db");
    let receiver_db = dir.path().join("receiver-short-peer-alias.db");
    let project = ProjectId("short-peer-rendering-alias-budget".into());

    let mut producer = SqliteStore::open(&producer_db).unwrap();
    let work = producer
        .create_work(
            &root_request(&project.0, "Task imported without local alias yet", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let initial_tree = producer.export_task_tree(&project).unwrap();

    // Notes-off receiver imports the task with NO local origin_machine alias enrolled yet
    // (`folder_head` has `origin_machine: None`).
    let mut receiver = SqliteStore::open(&receiver_db).unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &initial_tree,
        false,
        None,
        "init-unaliased",
        1,
    )
    .unwrap();
    let unaliased_head = crate::storage::work::task_sync::folder_head::FolderHead {
        project_id: project.clone(),
        profile: ExportProfile {
            include_notes: false,
            origin_machine: None,
        },
        previous: None,
        reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
        cut: crate::task_sync::progress::ExportCut {
            position: 1,
            anchor: None,
        },
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: None,
        disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
            commit: "1".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = receiver.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &unaliased_head).unwrap();
    tx.commit().unwrap();

    // Receiver claims and releases the task locally (unpublished local activity episode).
    let recv_item = receiver.get_work_item(work.work_id).unwrap();
    let claim = receiver
        .claim_work(
            &ClaimWorkRequest {
                work_id: work.work_id,
                expected_work_revision: recv_item.revision,
                expected_run_id: recv_item.active_run_id,
                holder: SessionId("coder-local-unaliased".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder-local-unaliased"),
                idempotency_key: "claim-local-unaliased".into(),
                claimed_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let recv_after_claim = receiver.get_work_item(work.work_id).unwrap();
    receiver
        .release_work(
            &ReleaseWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                expected_work_revision: recv_after_claim.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                holder: SessionId("coder-local-unaliased".into()),
                reason: "done preparing".into(),
                waiver_reason: Some("released before edits".into()),
                actor: actor("coder-local-unaliased"),
                idempotency_key: "release-local-unaliased".into(),
                released_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Measure receiver's local activity overhead under short peer alias "p" vs full 64-byte alias.
    let short_peer_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("p".into()),
    };
    let max_local_alias = "l".repeat(64);
    let max_local_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some(max_local_alias.clone()),
    };
    let short_base_len = crate::task_sync::pretty(
        &receiver
            .export_task_tree_with_options(&project, &short_peer_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    let max_base_len = crate::task_sync::pretty(
        &receiver
            .export_task_tree_with_options(&project, &max_local_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    assert!(
        max_base_len >= short_base_len + 120,
        "64-byte local alias adds >= 120 bytes over 1-byte peer alias: {short_base_len} vs {max_base_len}"
    );

    // Producer adds decisions that WOULD fit on receiver under short peer alias "p",
    // but OVERFLOW 1 MiB once receiver enrolls a valid 64-byte local alias!
    producer
        .seed_native_decisions_for_budget_test(
            &project,
            work.work_id,
            16,
            "KDEC",
            'k',
            62 * 1024,
            &actor("architect/peer"),
            at(10),
        )
        .unwrap();
    let prod_mid = producer.export_task_tree(&project).unwrap();
    let prod_mid_len = crate::task_sync::pretty(&prod_mid.tasks[0]).unwrap().len();
    let recv_no_act_len =
        crate::task_sync::pretty(&receiver.export_task_tree(&project).unwrap().tasks[0])
            .unwrap()
            .len();
    let short_act_overhead = short_base_len - recv_no_act_len;
    let max_act_overhead = max_base_len - recv_no_act_len;
    let mut probe = prod_mid.tasks[0].clone();
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::from_stored("7".repeat(64)).unwrap(),
            body: String::new(),
            author: crate::task_sync::SharedActor::from_actor(&actor("architect/peer")),
            recorded_at: at(30),
        });
    let empty_dec_overhead = crate::task_sync::pretty(&probe)
        .unwrap()
        .len()
        .checked_sub(prod_mid_len)
        .unwrap();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    // Pick a final decision body strictly between the 1-byte alias cap and the 64-byte alias cap.
    let body_len =
        limit - prod_mid_len - empty_dec_overhead - (short_act_overhead + max_act_overhead) / 2;
    assert!(prod_mid_len + empty_dec_overhead + body_len + short_act_overhead < limit);
    assert!(prod_mid_len + empty_dec_overhead + body_len + max_act_overhead > limit);
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect/peer".into()),
                body: "w".repeat(body_len),
                actor: actor("architect/peer"),
                idempotency_key: "kdec-between-aliases".into(),
                recorded_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let incoming_tree = producer.export_task_tree(&project).unwrap();

    // Import passing the peer's short rendering alias ("p") while receiver's local folder_head
    // has `origin_machine: None`: MUST STILL reserve 64-byte local alias width and HOLD!
    let import_res = apply_tree(
        &mut receiver,
        &project,
        &incoming_tree,
        false,
        Some("p"),
        "import-with-peer-rendering-alias",
        31,
    )
    .expect("import should return held decision_size_limit result");
    assert!(!import_res.changed, "overflowing update must be held");
    assert_eq!(import_res.tasks.len(), 1);
    assert_eq!(
        import_res.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert_eq!(
        import_res.tasks[0].reason.as_deref(),
        Some("decision_size_limit")
    );
    // Receiver can now enroll a full 64-byte local alias and export cleanly <= 1 MiB.
    let exported = receiver
        .export_task_tree_with_options(&project, &max_local_profile.options())
        .unwrap()
        .tree;
    assert!(
        crate::task_sync::pretty(&exported.tasks[0]).unwrap().len() <= limit,
        "held task remains exportable under a valid 64-byte local alias"
    );
}

fn create_open(store: &mut SqliteStore, project: &ProjectId, title: &str) -> crate::WorkItem {
    store
        .create_work(
            &root_request(&project.0, title, 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
}

#[test]
fn decision_only_incremental_import_on_released_task_avoids_replaying_claim_and_checkpoint_history()
{
    use crate::domain::{
        CheckpointWorkRequest, ClaimWorkRequest, RecordWorkPlanningDecisionRequest,
        ReleaseWorkRequest, ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch,
    };

    let measure = |churn: usize| -> (u64, u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let producer_db = dir.path().join("producer-released.db");
        let receiver_db = dir.path().join("receiver-released.db");
        let mut producer = SqliteStore::open(&producer_db).unwrap();
        let mut receiver = SqliteStore::open(&receiver_db).unwrap();
        let project = ProjectId("decision-released-inc".into());

        let work = create_open(&mut producer, &project, "Released task with long history");
        let initial = producer.export_task_tree(&project).unwrap();
        apply_tree(
            &mut receiver,
            &project,
            &initial,
            false,
            Some("receiver-host"),
            "init-released-import",
            10,
        )
        .unwrap();

        // Receiver claims, records `churn` checkpoints, releases, and records `churn` planning revisions.
        let r_item = receiver.get_work_item(work.work_id).unwrap();
        let claim = receiver
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: None,
                    expected_work_revision: r_item.revision,
                    holder: SessionId("coder/receiver".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/receiver"),
                    idempotency_key: "rel-claim".into(),
                    claimed_at: at(11),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..churn {
            receiver
                .checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: r_item.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        summary: format!("checkpoint {i}"),
                        evidence: Some(Vec::new()),
                        actor: actor("coder/receiver"),
                        idempotency_key: format!("rel-cp-{i}"),
                        checkpointed_at: at(12 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        receiver
            .release_work(
                &ReleaseWorkRequest {
                    work_id: work.work_id,
                    run_id: claim.run_id,
                    expected_work_revision: r_item.revision,
                    holder: claim.holder.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    reason: "done with phase".into(),
                    waiver_reason: Some("released before peer decision".into()),
                    actor: actor("coder/receiver"),
                    idempotency_key: "rel-release".into(),
                    released_at: at(500),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..churn {
            let cur = receiver.get_work_item(work.work_id).unwrap();
            receiver
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: cur.revision,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some(format!("Released task with long history {i}")),
                            ..Default::default()
                        },
                        actor: actor("planner/receiver"),
                        idempotency_key: format!("rel-rev-{i}"),
                        updated_at: at(501 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Sync receiver's released task + activity back to producer, then producer adds ONLY a decision.
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("receiver-host".into()),
        };
        let r_exported = receiver
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut producer,
            &project,
            &r_exported,
            false,
            Some("producer-host"),
            "sync-released-to-producer",
            900,
        )
        .unwrap();
        // Also align receiver's baseline with `r_exported`.
        apply_tree(
            &mut receiver,
            &project,
            &r_exported,
            false,
            Some("receiver-host"),
            "align-receiver-baseline",
            901,
        )
        .unwrap();

        let p_latest = producer.get_work_item(work.work_id).unwrap();
        let peer_dec = producer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: p_latest.revision,
                    session_id: SessionId("architect/peer".into()),
                    body: "Late decision on previously claimed and released task".into(),
                    actor: actor("architect/peer"),
                    idempotency_key: "rel-peer-dec".into(),
                    recorded_at: at(902),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_doc = producer
            .export_task_tree_with_options(
                &project,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: Some("producer-host".into()),
                }
                .options(),
            )
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .next()
            .unwrap();

        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &receiver.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = receiver.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let changes = std::collections::BTreeMap::from([(work.work_id, Some(late_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let trace = crate::storage::work::cost::sqlite::start();
        let _outcome = receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &profile,
                    head: &head_id,
                    incoming: crate::storage::work::task_sync::folder_head::FolderSource {
                        commit: "b".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(903),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let work_cost = crate::storage::work::cost::finish();
        let event_decodes = work_cost["total"]["work_event_decodes"]
            .as_u64()
            .unwrap_or(0);
        let recaptures = crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES
            .with(std::cell::Cell::get);

        let (found, _) = receiver
            .lookup_planning_decision(&project, work.work_id, &peer_dec.evidence)
            .unwrap()
            .expect("late peer decision must be admitted on released task");
        assert_eq!(
            found.body,
            "Late decision on previously claimed and released task"
        );
        (sqlite_cost.total.vm_steps, event_decodes, recaptures)
    };

    let (small_steps, small_decodes, small_recaptures) = measure(2);
    let (large_steps, large_decodes, large_recaptures) = measure(120);
    assert_eq!(small_recaptures, 0);
    assert_eq!(large_recaptures, 0);
    assert_eq!(
        small_decodes, large_decodes,
        "decision-only incremental import on released task must decode identical boundary events across 120 checkpoints+revisions: {small_decodes} vs {large_decodes}"
    );
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "decision-only incremental import on released task must not scale with 120 checkpoints+revisions: {small_steps} vs {large_steps}"
    );
}

#[test]
fn decision_budget_stays_constant_across_skipped_revisions_between_release_and_reclaim() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest, ReviseWorkRequest,
        WorkPlanningAuthority, WorkRevisionPatch,
    };

    let measure = |skipped_revisions: usize| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rev-between-fences.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-rev-churn".into());
        let work = create_open(&mut store, &project, "Released then revised then reclaimed");

        let claim1 = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/a".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/a"),
                    idempotency_key: "rev-claim-1".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .release_work(
                &ReleaseWorkRequest {
                    work_id: work.work_id,
                    run_id: claim1.run_id,
                    expected_work_revision: work.revision,
                    holder: claim1.holder.clone(),
                    claim_id: claim1.claim_id,
                    claim_fence: claim1.fence,
                    reason: "release before revisions".into(),
                    waiver_reason: Some("release".into()),
                    actor: actor("coder/a"),
                    idempotency_key: "rev-release-1".into(),
                    released_at: at(11),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..skipped_revisions {
            let cur = store.get_work_item(work.work_id).unwrap();
            store
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: cur.revision,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some(format!("Skipped revision {i}")),
                            ..Default::default()
                        },
                        actor: actor("planner/a"),
                        idempotency_key: format!("skip-rev-{i}"),
                        updated_at: at(12 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        let latest = store.get_work_item(work.work_id).unwrap();
        store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: latest.active_run_id,
                    expected_work_revision: latest.revision,
                    holder: SessionId("coder/b".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/b"),
                    idempotency_key: "rev-claim-2".into(),
                    claimed_at: at(500),
                    recovery_reason: Some("reclaim after revisions".into()),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("architect/a".into()),
                    body: "Decision after skipped revisions between release and reclaim".into(),
                    actor: actor("architect/a"),
                    idempotency_key: "dec-after-rev-churn".into(),
                    recorded_at: at(501),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        let steps = cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(steps > 0, "budget_activity_run_events query must run");
        let decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);
        assert!(store.verify_all().unwrap().is_healthy());
        (steps, decodes)
    };

    let (small_steps, small_decodes) = measure(8);
    let (large_steps, large_decodes) = measure(200);
    assert_eq!(small_decodes, 3, "expected Claimed, Released, Claimed");
    assert_eq!(large_decodes, 3, "expected Claimed, Released, Claimed");
    assert_eq!(
        small_steps, large_steps,
        "activity budget query VM steps must stay identical across 200 skipped revisions: {small_steps} vs {large_steps}"
    );
}

#[test]
fn decision_budget_stays_constant_across_operator_transfer_handoff_churn_with_and_without_successor()
 {
    use crate::domain::{
        CancelWorkHandoffRequest, CheckpointWorkRequest, ClaimWorkRequest, OfferWorkHandoffRequest,
        RecordWorkPlanningDecisionRequest, ReleaseWorkRequest, TransferWorkClaimRequest,
    };

    let measure = |handoff_pairs: usize, with_successor: bool| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("operator-handoff-churn.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-op-transfer".into());
        let work = create_open(&mut store, &project, "Operator transfer handoff churn");

        let claim1 = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/orig".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/orig"),
                    idempotency_key: "op-claim-1".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let transfer = store
            .transfer_work_claim(
                &TransferWorkClaimRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    claim_id: claim1.claim_id,
                    claim_fence: claim1.fence,
                    claim_revision: claim1.revision,
                    successor: Some(SessionId("coder/succ".into())),
                    by: "operator/lead".into(),
                    reason: "reassign active claim".into(),
                    idempotency_key: "op-transfer-1".into(),
                },
                || at(11),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let succ_claim = transfer.successor.expect("successor claim");

        // Successor repeatedly offers and cancels handoffs before any qualifying successor action.
        for i in 0..handoff_pairs {
            let offer = store
                .offer_work_handoff(
                    &OfferWorkHandoffRequest {
                        work_id: work.work_id,
                        run_id: succ_claim.run_id,
                        expected_work_revision: work.revision,
                        from: succ_claim.holder.clone(),
                        to: SessionId("coder/other".into()),
                        claim_id: succ_claim.claim_id,
                        claim_fence: succ_claim.fence,
                        ttl_seconds: 600,
                        checkpoint_summary: format!("offer cp {i}"),
                        actor: actor("coder/succ"),
                        idempotency_key: format!("op-offer-{i}"),
                        offered_at: at(20 + (i as i64) * 2),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .cancel_work_handoff(
                    &CancelWorkHandoffRequest {
                        work_id: work.work_id,
                        run_id: succ_claim.run_id,
                        expected_work_revision: work.revision,
                        holder: succ_claim.holder.clone(),
                        offer_id: offer.offer_id,
                        claim_id: succ_claim.claim_id,
                        claim_fence: succ_claim.fence,
                        reason: format!("cancel {i}"),
                        actor: actor("coder/succ"),
                        idempotency_key: format!("op-cancel-{i}"),
                        cancelled_at: at(21 + (i as i64) * 2),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        if with_successor {
            // First qualifying successor action (plus an extra checkpoint that must NOT be indexed).
            for j in 0..3 {
                store
                    .checkpoint_work(
                        &CheckpointWorkRequest {
                            work_id: work.work_id,
                            run_id: succ_claim.run_id,
                            expected_work_revision: work.revision,
                            holder: succ_claim.holder.clone(),
                            claim_id: succ_claim.claim_id,
                            claim_fence: succ_claim.fence,
                            summary: format!("qualifying cp {j}"),
                            evidence: Some(Vec::new()),
                            actor: actor("coder/succ"),
                            idempotency_key: format!("op-succ-cp-{j}"),
                            checkpointed_at: at(500 + j),
                        },
                        &crate::DevelopmentNoopRedactor,
                    )
                    .unwrap();
            }
        } else {
            // Release without any qualifying successor action: PendingSuccessor must reset cleanly.
            store
                .release_work(
                    &ReleaseWorkRequest {
                        work_id: work.work_id,
                        run_id: succ_claim.run_id,
                        expected_work_revision: work.revision,
                        holder: succ_claim.holder.clone(),
                        claim_id: succ_claim.claim_id,
                        claim_fence: succ_claim.fence,
                        reason: "released without qualifying action".into(),
                        waiver_reason: Some("waived".into()),
                        actor: actor("coder/succ"),
                        idempotency_key: "op-rel-no-succ".into(),
                        released_at: at(500),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Verify parity between projection-backed budget capture and full canonical replay.
        let item = store.get_work_item(work.work_id).unwrap();
        let all_events = crate::storage::work::query::canonical_work_event_records_for_item(
            &store.connection,
            work.work_id,
        )
        .unwrap();
        let full_replay =
            crate::storage::work::task_sync::activity::native(&item, &all_events, "box-a").unwrap();
        let budgeted = crate::storage::work::task_sync::shared::capture_activity_for_budget(
            &store.connection,
            &item,
            Some("box-a"),
        )
        .unwrap();
        let expected_map = if full_replay.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            std::collections::BTreeMap::from([("box-a".to_owned(), full_replay)])
        };
        assert_eq!(budgeted, expected_map);

        crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("architect/a".into()),
                    body: "Decision after operator transfer handoff churn".into(),
                    actor: actor("architect/a"),
                    idempotency_key: "dec-op-churn".into(),
                    recorded_at: at(600),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        let steps = cost["total"]["sql"]
            .get("budget_activity_run_events")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(steps > 0, "budget_activity_run_events query must run");
        let decodes = crate::storage::work::task_sync::shared::BUDGET_ACTIVITY_EVENT_DECODES
            .with(std::cell::Cell::get);
        assert!(store.verify_all().unwrap().is_healthy());
        (steps, decodes)
    };

    // With qualifying successor after churn: Claimed, Released (transfer), Claimed (transfer), Checkpointed (1st only) = 4.
    let (small_succ_steps, small_succ_decodes) = measure(4, true);
    let (large_succ_steps, large_succ_decodes) = measure(120, true);
    assert_eq!(small_succ_decodes, 4);
    assert_eq!(large_succ_decodes, 4);
    assert_eq!(
        small_succ_steps, large_succ_steps,
        "operator-transfer successor query VM steps must stay identical across 120 offer/cancel pairs: {small_succ_steps} vs {large_succ_steps}"
    );

    // Absent qualifying successor (reset by release): the operator Claimed and its
    // reset Released produced no episode and stay shareable=0, so only the initial
    // shareable Claimed + Released (transfer) = 2 events are decoded.
    let (small_abs_steps, small_abs_decodes) = measure(4, false);
    let (large_abs_steps, large_abs_decodes) = measure(120, false);
    assert_eq!(small_abs_decodes, 2);
    assert_eq!(large_abs_decodes, 2);
    assert_eq!(
        small_abs_steps, large_abs_steps,
        "operator-transfer absent-successor VM steps must stay identical across 120 offer/cancel pairs: {small_abs_steps} vs {large_abs_steps}"
    );
}

#[test]
fn notes_enabled_decision_budget_skips_excluded_local_notes_and_enforces_eligible_tail_limit() {
    use crate::domain::{
        ClaimWorkRequest, RecordGateEvidenceRequest, RecordWorkObservationRequest,
        RecordWorkPlanningDecisionRequest,
    };

    let measure = |excluded_count: usize| -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("notes-excluded-budget.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-notes-budget".into());
        let work = create_open(&mut store, &project, "Notes-enabled excluded history");

        // Enroll a notes-enabled folder head so decision authoring budgets local notes.
        let profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("box-notes".into()),
        };
        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let claim = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/notes".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/notes"),
                    idempotency_key: "notes-claim".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        // Accumulate excluded local history: private `--ref` observations AND local gates.
        for i in 0..excluded_count {
            store
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        session_id: SessionId("observer/priv".into()),
                        summary: format!("Private observation with ref {i}"),
                        refs: vec![format!("file:///local/path/{i}.rs")],
                        actor: crate::domain::non_holder_note_actor(actor("observer/priv")),
                        idempotency_key: format!("priv-obs-{i}"),
                        recorded_at: at(20 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .record_gate_evidence(
                    &RecordGateEvidenceRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: work.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        name: format!("gate-{i}"),
                        failed: Vec::new(),
                        evidence_ref: None,
                        actor: actor("coder/notes"),
                        recorded_at: at(500 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Append ONE eligible shareable native note at the tail.
        store
            .record_work_observation(
                &RecordWorkObservationRequest {
                    status: false,
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("observer/pub".into()),
                    summary: "Eligible shareable tail note".into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(actor("observer/pub")),
                    idempotency_key: "eligible-tail-note".into(),
                    recorded_at: at(999),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        crate::storage::work::cost::start();
        let trace = crate::storage::work::cost::sqlite::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("architect/notes".into()),
                    body: "Compact decision with fixed eligible tail note".into(),
                    actor: actor("architect/notes"),
                    idempotency_key: "dec-notes-cost".into(),
                    recorded_at: at(1000),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let work_cost = crate::storage::work::cost::finish();
        let note_steps = work_cost["total"]["sql"]
            .get("shareable_native_notes")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            note_steps > 0,
            "shareable_native_notes projection must be read"
        );
        assert!(store.verify_all().unwrap().is_healthy());
        (note_steps, sqlite_cost.total.vm_steps)
    };

    let (small_note_steps, small_total) = measure(8);
    let (large_note_steps, large_total) = measure(150);
    assert_eq!(
        small_note_steps, large_note_steps,
        "shareable_native_notes query VM steps must stay constant across 300 excluded notes: {small_note_steps} vs {large_note_steps}"
    );
    assert!(
        small_total.abs_diff(large_total) <= 200,
        "total decision authoring SQLite VM steps must stay constant across 300 excluded notes: {small_total} vs {large_total}"
    );

    // Also verify the eligible tail note IS budgeted at the 1 MiB boundary under notes-on,
    // while the same large tail note is skipped under notes-off.
    for include_notes in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("tail-limit-{include_notes}.db"));
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-tail-limit".into());
        let work = create_open(&mut store, &project, "Eligible tail size boundary");
        let profile = ExportProfile {
            include_notes,
            origin_machine: Some("box-limit".into()),
        };
        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // Fill ~970 KiB with eligible unpublished shareable observations.
        let chunk = "n".repeat(30 * 1024);
        for i in 0..33 {
            store
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        session_id: SessionId("observer/bulk".into()),
                        summary: format!("{i}:{chunk}"),
                        refs: Vec::new(),
                        actor: crate::domain::non_holder_note_actor(actor("observer/bulk")),
                        idempotency_key: format!("bulk-obs-{i}"),
                        recorded_at: at(10 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        let res = store.record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id: work.work_id,
                expected_work_revision: work.revision,
                session_id: SessionId("architect/limit".into()),
                body: "d".repeat(60 * 1024),
                actor: actor("architect/limit"),
                idempotency_key: "dec-over-limit".into(),
                recorded_at: at(100),
            },
            &crate::DevelopmentNoopRedactor,
        );
        if include_notes {
            assert!(
                res.is_err(),
                "notes-on must budget eligible unpublished native notes and refuse >1 MiB"
            );
        } else {
            assert!(
                res.is_ok(),
                "notes-off must skip native notes and admit the 60 KiB decision: {res:?}"
            );
        }
    }
}

#[test]
fn sync_projections_old_store_refusal_repair_drift_verification_and_parity() {
    use crate::domain::{
        CancelWorkHandoffRequest, CheckpointWorkRequest, ClaimWorkRequest, OfferWorkHandoffRequest,
        RecordGateEvidenceRequest, RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest,
        TransferWorkClaimRequest,
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("projection-lifecycle.db");
    let project = ProjectId("projection-lifecycle".into());
    let work_id;
    let exported_before;
    {
        let mut store = SqliteStore::open(&db).unwrap();
        let work = create_open(&mut store, &project, "Projection repair parity");
        work_id = work.work_id;
        let claim = store
            .claim_work(
                &ClaimWorkRequest {
                    work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/a".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/a"),
                    idempotency_key: "pl-claim".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let transfer = store
            .transfer_work_claim(
                &TransferWorkClaimRequest {
                    project_id: project.clone(),
                    work_id,
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    claim_revision: claim.revision,
                    successor: Some(SessionId("coder/b".into())),
                    by: "operator/a".into(),
                    reason: "transfer".into(),
                    idempotency_key: "pl-transfer".into(),
                },
                || at(11),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let succ = transfer.successor.unwrap();
        let offer = store
            .offer_work_handoff(
                &OfferWorkHandoffRequest {
                    work_id,
                    run_id: succ.run_id,
                    expected_work_revision: work.revision,
                    from: succ.holder.clone(),
                    to: SessionId("coder/c".into()),
                    claim_id: succ.claim_id,
                    claim_fence: succ.fence,
                    ttl_seconds: 600,
                    checkpoint_summary: "offer".into(),
                    actor: actor("coder/b"),
                    idempotency_key: "pl-offer".into(),
                    offered_at: at(12),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .cancel_work_handoff(
                &CancelWorkHandoffRequest {
                    work_id,
                    run_id: succ.run_id,
                    expected_work_revision: work.revision,
                    holder: succ.holder.clone(),
                    offer_id: offer.offer_id,
                    claim_id: succ.claim_id,
                    claim_fence: succ.fence,
                    reason: "cancel".into(),
                    actor: actor("coder/b"),
                    idempotency_key: "pl-cancel".into(),
                    cancelled_at: at(13),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .checkpoint_work(
                &CheckpointWorkRequest {
                    work_id,
                    run_id: succ.run_id,
                    expected_work_revision: work.revision,
                    holder: succ.holder.clone(),
                    claim_id: succ.claim_id,
                    claim_fence: succ.fence,
                    summary: "first qualifying cp".into(),
                    evidence: Some(Vec::new()),
                    actor: actor("coder/b"),
                    idempotency_key: "pl-cp".into(),
                    checkpointed_at: at(14),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .record_gate_evidence(
                &RecordGateEvidenceRequest {
                    work_id,
                    run_id: succ.run_id,
                    expected_work_revision: work.revision,
                    holder: succ.holder.clone(),
                    claim_id: succ.claim_id,
                    claim_fence: succ.fence,
                    name: "g".into(),
                    failed: Vec::new(),
                    evidence_ref: None,
                    actor: actor("coder/b"),
                    recorded_at: at(15),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .record_work_observation(
                &RecordWorkObservationRequest {
                    status: false,
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("obs/priv".into()),
                    summary: "private ref".into(),
                    refs: vec!["file:///a.rs".into()],
                    actor: crate::domain::non_holder_note_actor(actor("obs/priv")),
                    idempotency_key: "pl-priv".into(),
                    recorded_at: at(16),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .record_work_observation(
                &RecordWorkObservationRequest {
                    status: false,
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("obs/pub".into()),
                    summary: "shareable note".into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(actor("obs/pub")),
                    idempotency_key: "pl-pub".into(),
                    recorded_at: at(17),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("arch/a".into()),
                    body: "Decision before repair".into(),
                    actor: actor("arch/a"),
                    idempotency_key: "pl-dec".into(),
                    recorded_at: at(18),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        assert!(store.verify_all().unwrap().is_healthy());
        exported_before = store
            .export_task_tree_with_options(
                &project,
                &ExportProfile {
                    include_notes: true,
                    origin_machine: Some("box-a".into()),
                }
                .options(),
            )
            .unwrap()
            .tree;
    }

    // 1. Simulate pre-projection store: drop both rebuildable tables and verify ordinary open
    //    refuses with ProjectionRepairRequired WITHOUT mutating sqlite_master.
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute_batch(
            "DROP TABLE work_activity_events; DROP TABLE work_shareable_native_notes;",
        )
        .unwrap();
        let before_schema = crate::storage::test_database_shape_snapshot(&raw).unwrap();
        drop(raw);

        let err = SqliteStore::open(&db)
            .err()
            .expect("old store must refuse open");
        assert_eq!(
            crate::storage::store_open_refusal_kind(&err),
            crate::storage::StoreOpenRefusalKind::ProjectionRepairRequired,
            "unexpected refusal kind: {err}"
        );
        let raw_after = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&raw_after).unwrap(),
            before_schema,
            "refused open must not write or alter schema"
        );
    }

    // 2. Explicit projection repair rebuilds both tables cleanly and restores full health + parity.
    let repair_report = SqliteStore::repair_rebuildable_projections(&db).unwrap();
    assert!(repair_report.is_healthy(), "{repair_report:?}");
    {
        let store = SqliteStore::open(&db).unwrap();
        assert!(store.verify_all().unwrap().is_healthy());
        let exported_after = store
            .export_task_tree_with_options(
                &project,
                &ExportProfile {
                    include_notes: true,
                    origin_machine: Some("box-a".into()),
                }
                .options(),
            )
            .unwrap()
            .tree;
        assert_eq!(exported_after, exported_before);

        // 3. Corrupt/delete rows in both projections: verify_all must flag both by table name.
        store
            .connection
            .execute("DELETE FROM work_activity_events", [])
            .unwrap();
        store
            .connection
            .execute("DELETE FROM work_shareable_native_notes", [])
            .unwrap();
        let drifted = store.verify_all().unwrap();
        assert!(!drifted.is_healthy());
        assert!(
            drifted
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_activity_events:")),
            "expected work_activity_events drift finding: {:?}",
            drifted.invalid_work_records
        );
        assert!(
            drifted
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_shareable_native_notes:")),
            "expected work_shareable_native_notes drift finding: {:?}",
            drifted.invalid_work_records
        );
    }

    // 4. Repair again restores full health.
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn decision_only_incremental_import_on_child_avoids_replaying_native_parent_history() {
    use crate::domain::{
        CheckpointWorkRequest, ChildRequirement, ClaimWorkRequest, DecomposeWorkRequest,
        RecordWorkPlanningDecisionRequest, ReleaseWorkRequest, ReviseWorkRequest,
        WorkPlanningAuthority, WorkRevisionPatch,
    };

    let measure = |parent_churn: usize| -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let host_a_db = dir.path().join("host-a-parent.db");
        let host_b_db = dir.path().join("host-b-child.db");
        let mut host_a = SqliteStore::open(&host_a_db).unwrap();
        let mut host_b = SqliteStore::open(&host_b_db).unwrap();
        let project = ProjectId("decision-native-parent".into());

        // Host A creates & publishes native parent P.
        let parent = create_open(&mut host_a, &project, "Native parent on host A");
        let p_tree = host_a.export_task_tree(&project).unwrap();
        apply_tree(
            &mut host_b,
            &project,
            &p_tree,
            false,
            Some("host-b"),
            "b-import-parent",
            10,
        )
        .unwrap();

        // Host B creates child C of parent P and syncs it to Host A.
        let b_parent = host_b.get_work_item(parent.work_id).unwrap();
        let child = host_b
            .decompose_work(
                &DecomposeWorkRequest {
                    parent_id: parent.work_id,
                    expected_parent_revision: b_parent.revision,
                    children: vec![crate::storage::work::test_support::child(
                        "Child task on B",
                        ChildRequirement::Required,
                        "child-b",
                    )],
                    prerequisites: Vec::new(),
                    authority: WorkPlanningAuthority::Project,
                    actor: actor("planner/b"),
                    idempotency_key: "b-create-child".into(),
                    created_at: at(11),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .children
            .into_iter()
            .next()
            .unwrap();
        let b_tree = host_b.export_task_tree(&project).unwrap();
        apply_tree(
            &mut host_a,
            &project,
            &b_tree,
            false,
            Some("host-a"),
            "a-import-child",
            12,
        )
        .unwrap();

        // Host A accumulates `parent_churn` checkpoints + revisions on its unchanged native parent P.
        let a_parent = host_a.get_work_item(parent.work_id).unwrap();
        let claim = host_a
            .claim_work(
                &ClaimWorkRequest {
                    work_id: parent.work_id,
                    expected_run_id: a_parent.active_run_id,
                    expected_work_revision: a_parent.revision,
                    holder: SessionId("coder/a".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/a"),
                    idempotency_key: "a-claim-parent".into(),
                    claimed_at: at(13),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..parent_churn {
            host_a
                .checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id: parent.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: a_parent.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        summary: format!("parent cp {i}"),
                        evidence: Some(Vec::new()),
                        actor: actor("coder/a"),
                        idempotency_key: format!("p-cp-{i}"),
                        checkpointed_at: at(14 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        host_a
            .release_work(
                &ReleaseWorkRequest {
                    work_id: parent.work_id,
                    run_id: claim.run_id,
                    expected_work_revision: a_parent.revision,
                    holder: claim.holder.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    reason: "done".into(),
                    waiver_reason: Some("waived".into()),
                    actor: actor("coder/a"),
                    idempotency_key: "a-release-parent".into(),
                    released_at: at(400),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..parent_churn {
            let cur = host_a.get_work_item(parent.work_id).unwrap();
            host_a
                .revise_work(
                    &ReviseWorkRequest {
                        work_id: parent.work_id,
                        expected_revision: cur.revision,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some(format!("Native parent rev {i}")),
                            ..Default::default()
                        },
                        actor: actor("planner/a"),
                        idempotency_key: format!("p-rev-{i}"),
                        updated_at: at(401 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Sync Host A's current parent state so Host A's head cut is clean, then Host B adds ONLY a decision to child C.
        let a_synced = host_a.export_task_tree(&project).unwrap();
        apply_tree(
            &mut host_b,
            &project,
            &a_synced,
            false,
            Some("host-b"),
            "b-sync-parent",
            800,
        )
        .unwrap();
        let b_child = host_b.get_work_item(child.work_id).unwrap();
        let peer_dec = host_b
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: child.work_id,
                    expected_work_revision: b_child.revision,
                    session_id: SessionId("architect/b".into()),
                    body: "Late decision on child without replaying parent history".into(),
                    actor: actor("architect/b"),
                    idempotency_key: "b-child-dec".into(),
                    recorded_at: at(801),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_child_doc = host_b
            .export_task_tree(&project)
            .unwrap()
            .tasks
            .into_iter()
            .find(|t| t.id == child.work_id)
            .unwrap();

        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("host-a".into()),
        };
        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &host_a.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 2,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 2,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = host_a.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let changes = std::collections::BTreeMap::from([(child.work_id, Some(late_child_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        crate::storage::work::cost::start();
        let trace = crate::storage::work::cost::sqlite::start();
        host_a
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &profile,
                    head: &head_id,
                    incoming: crate::storage::work::task_sync::folder_head::FolderSource {
                        commit: "b".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 2,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(802),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let work_cost = crate::storage::work::cost::finish();
        let event_decodes = work_cost["total"]["work_event_decodes"]
            .as_u64()
            .unwrap_or(0);

        let (found, _) = host_a
            .lookup_planning_decision(&project, child.work_id, &peer_dec.evidence)
            .unwrap()
            .expect("child decision must be admitted");
        assert_eq!(
            found.body,
            "Late decision on child without replaying parent history"
        );
        (sqlite_cost.total.vm_steps, event_decodes)
    };

    let (small_steps, small_decodes) = measure(2);
    let (large_steps, large_decodes) = measure(120);
    assert_eq!(
        small_decodes, large_decodes,
        "child decision-only import must decode identical work_events regardless of native parent history: {small_decodes} vs {large_decodes}"
    );
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "child decision-only import SQLite work must not grow with native parent history: {small_steps} vs {large_steps}"
    );
}

#[test]
fn notes_enabled_decision_only_incremental_import_skips_excluded_private_notes_and_gates() {
    use crate::domain::{
        ClaimWorkRequest, RecordGateEvidenceRequest, RecordWorkObservationRequest,
        RecordWorkPlanningDecisionRequest,
    };

    let measure = |excluded_count: usize| -> (u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let producer_db = dir.path().join("producer-notes-inc.db");
        let receiver_db = dir.path().join("receiver-notes-inc.db");
        let mut producer = SqliteStore::open(&producer_db).unwrap();
        let mut receiver = SqliteStore::open(&receiver_db).unwrap();
        let project = ProjectId("decision-notes-inc".into());

        let work = create_open(&mut producer, &project, "Notes-on incremental import");
        let prod_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("prod-box".into()),
        };
        let recv_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("recv-box".into()),
        };
        let init_tree = producer
            .export_task_tree_with_options(&project, &prod_profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut receiver,
            &project,
            &init_tree,
            true,
            Some("recv-box"),
            "init-notes-inc",
            10,
        )
        .unwrap();

        // Receiver accumulates `excluded_count` private `--ref` observations and local gates.
        let r_item = receiver.get_work_item(work.work_id).unwrap();
        let claim = receiver
            .claim_work(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: r_item.active_run_id,
                    expected_work_revision: r_item.revision,
                    holder: SessionId("coder/recv".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/recv"),
                    idempotency_key: "recv-notes-claim".into(),
                    claimed_at: at(11),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        for i in 0..excluded_count {
            receiver
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id: work.work_id,
                        expected_work_revision: r_item.revision,
                        session_id: SessionId("obs/priv".into()),
                        summary: format!("Excluded private note {i}"),
                        refs: vec![format!("file:///priv/{i}.rs")],
                        actor: crate::domain::non_holder_note_actor(actor("obs/priv")),
                        idempotency_key: format!("inc-priv-obs-{i}"),
                        recorded_at: at(20 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            receiver
                .record_gate_evidence(
                    &RecordGateEvidenceRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: r_item.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        name: format!("inc-gate-{i}"),
                        failed: Vec::new(),
                        evidence_ref: None,
                        actor: actor("coder/recv"),
                        recorded_at: at(400 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Sync receiver's activity to producer, then producer adds ONLY a decision.
        let r_synced = receiver
            .export_task_tree_with_options(&project, &recv_profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut producer,
            &project,
            &r_synced,
            true,
            Some("prod-box"),
            "prod-sync-recv",
            800,
        )
        .unwrap();
        apply_tree(
            &mut receiver,
            &project,
            &r_synced,
            true,
            Some("recv-box"),
            "recv-align",
            801,
        )
        .unwrap();

        let p_latest = producer.get_work_item(work.work_id).unwrap();
        let peer_dec = producer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: p_latest.revision,
                    session_id: SessionId("arch/prod".into()),
                    body: "Notes-on peer decision without scanning private notes".into(),
                    actor: actor("arch/prod"),
                    idempotency_key: "notes-inc-dec".into(),
                    recorded_at: at(802),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_doc = producer
            .export_task_tree_with_options(&project, &prod_profile.options())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .next()
            .unwrap();

        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: recv_profile.clone(),
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &receiver.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
                commit: "a".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: "a".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = receiver.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let changes = std::collections::BTreeMap::from([(work.work_id, Some(late_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES.with(|c| c.set(0));
        let trace = crate::storage::work::cost::sqlite::start();
        receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &recv_profile,
                    head: &head_id,
                    incoming: crate::storage::work::task_sync::folder_head::FolderSource {
                        commit: "b".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(803),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let recaptures = crate::storage::work::task_sync::folder_import::DELTA_IMPORT_RECAPTURES
            .with(std::cell::Cell::get);

        let (found, _) = receiver
            .lookup_planning_decision(&project, work.work_id, &peer_dec.evidence)
            .unwrap()
            .expect("peer decision must be admitted with notes enabled");
        assert_eq!(
            found.body,
            "Notes-on peer decision without scanning private notes"
        );
        (sqlite_cost.total.vm_steps, recaptures)
    };

    let (small_steps, small_recaptures) = measure(8);
    let (large_steps, large_recaptures) = measure(150);
    assert_eq!(small_recaptures, 0);
    assert_eq!(large_recaptures, 0);
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "notes-enabled decision-only incremental import must not scale with 300 excluded local notes/gates: {small_steps} vs {large_steps}"
    );
}

#[test]
fn notes_enabled_decision_budget_skips_historical_foreign_and_native_withdrawn_notes() {
    use crate::domain::{RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest};

    let measure = |withdrawn_batches: usize| -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("withdrawn-churn.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-withdrawn-churn".into());
        let work = create_open(&mut store, &project, "Withdrawn note churn");
        let profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("box-w".into()),
        };

        // Create `withdrawn_batches` native shareable notes and withdraw BOTH them
        // and `withdrawn_batches` foreign notes through ordinary notes-enabled imports.
        let mut native_ids = Vec::new();
        for i in 0..withdrawn_batches {
            let cap = store
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        session_id: SessionId("obs/native".into()),
                        summary: format!("Native shareable note {i}"),
                        refs: Vec::new(),
                        actor: crate::domain::non_holder_note_actor(actor("obs/native")),
                        idempotency_key: format!("wd-nat-{i}"),
                        recorded_at: at(10 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            native_ids.push(cap.evidence);
        }

        // First admit all native notes + batch 0 of foreign notes.
        let mut tree = store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree;
        for i in 0..withdrawn_batches {
            let foreign_id = crate::CanonicalObject::freeze(&format!("foreign-note-{i}"))
                .unwrap()
                .key()
                .clone();
            tree.tasks[0]
                .notes
                .push(crate::task_sync::notes::SharedNote {
                    id: foreign_id,
                    kind: crate::task_sync::notes::SharedNoteKind::Generic,
                    body: format!("Foreign note {i}"),
                    author: crate::task_sync::SharedActor::from_actor(&actor("peer/obs")),
                    recorded_at: at(300 + i as i64),
                    origin_machine: "peer-box".into(),
                });
        }
        tree.tasks[0]
            .notes
            .sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        apply_tree(
            &mut store,
            &project,
            &tree,
            true,
            Some("box-w"),
            "admit-all-notes",
            500,
        )
        .unwrap();

        // Now withdraw ALL admitted notes (both native and foreign) via an empty-notes import.
        let mut empty_tree = tree.clone();
        empty_tree.tasks[0].notes.clear();
        apply_tree(
            &mut store,
            &project,
            &empty_tree,
            true,
            Some("box-w"),
            "withdraw-all-notes",
            501,
        )
        .unwrap();

        // Confirm all 2 * withdrawn_batches rows are in `work_task_sync_withdrawn_notes`.
        let wd_count: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_task_sync_withdrawn_notes WHERE work_id = ?1",
                [work.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(wd_count, (2 * withdrawn_batches) as i64);

        // Append ONE live non-withdrawn native shareable note at the tail.
        store
            .record_work_observation(
                &RecordWorkObservationRequest {
                    status: false,
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("obs/live".into()),
                    summary: "Single live shareable native note after withdrawals".into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(actor("obs/live")),
                    idempotency_key: "wd-live-tail".into(),
                    recorded_at: at(502),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        assert!(store.verify_all().unwrap().is_healthy());

        crate::storage::work::cost::start();
        let trace = crate::storage::work::cost::sqlite::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("arch/w".into()),
                    body: "Decision budgeted without scanning withdrawn note history".into(),
                    actor: actor("arch/w"),
                    idempotency_key: "dec-after-wd".into(),
                    recorded_at: at(503),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        let work_cost = crate::storage::work::cost::finish();
        let note_steps = work_cost["total"]["sql"]
            .get("shareable_native_notes")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(note_steps > 0, "shareable_native_notes must be queried");

        // Verify repair preserves exact withdrawn partition and full health.
        drop(store);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        let non_wd_count: i64 = reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_shareable_native_notes WHERE work_id = ?1 AND withdrawn = 0",
                [work.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(non_wd_count, 1);

        (note_steps, sqlite_cost.total.vm_steps)
    };

    let (small_note_steps, small_total) = measure(4);
    let (large_note_steps, large_total) = measure(80);
    assert_eq!(
        small_note_steps, large_note_steps,
        "shareable_native_notes VM steps must stay identical across 160 withdrawn foreign+native notes: {small_note_steps} vs {large_note_steps}"
    );
    assert!(
        small_total.abs_diff(large_total) <= 200,
        "total decision authoring VM steps must stay constant across 160 withdrawn foreign+native notes: {small_total} vs {large_total}"
    );
}

#[test]
fn notes_enabled_decision_only_sync_ref_export_skips_excluded_private_notes_and_gates() {
    use crate::domain::{
        RecordGateEvidenceRequest, RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest,
    };
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderExportTarget, FolderHead, FolderHeadReason, FolderSource,
    };

    let measure = |private_count: usize| -> u64 {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("decision-sync-ref-export-notes-on".into());
        let work = create_open(&mut store, &project, "SyncRef export with private notes");
        let profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("prod-box".into()),
        };

        let claim = store
            .claim_work(
                &crate::domain::ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/prod".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/prod"),
                    idempotency_key: "sr-claim".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let item = store.get_work_item(work.work_id).unwrap();

        for i in 0..private_count {
            store
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id: work.work_id,
                        expected_work_revision: item.revision,
                        session_id: SessionId("obs/prod".into()),
                        summary: format!("Producer private observation {i}"),
                        refs: vec![format!("evidence://prod-private/{i}")],
                        actor: crate::domain::non_holder_note_actor(actor("obs/prod")),
                        idempotency_key: format!("sr-priv-obs-{i}"),
                        recorded_at: at(20 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .record_gate_evidence(
                    &RecordGateEvidenceRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: item.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        name: format!("sr-gate-{i}"),
                        failed: Vec::new(),
                        evidence_ref: None,
                        actor: actor("coder/prod"),
                        recorded_at: at(300 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        // Enroll baseline and committed folder head AFTER the private notes/gates exist.
        let initial = store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut store,
            &project,
            &initial,
            true,
            Some("prod-box"),
            "sr-enroll",
            600,
        )
        .unwrap();
        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "c".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "c".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // Now add ONLY a portable planning decision.
        let latest = store.get_work_item(work.work_id).unwrap();
        let dec = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id: work.work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/prod".into()),
                    body: "Producer decision exported via SyncRef without scanning private notes"
                        .into(),
                    actor: actor("arch/prod"),
                    idempotency_key: "sr-dec".into(),
                    recorded_at: at(601),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        // Measure SyncRef incremental export (ordinary sync path).
        let holds = std::collections::BTreeSet::new();
        let trace = crate::storage::work::cost::sqlite::start();
        let sync_plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::SyncRef(&holds),
            )
            .unwrap();
        let sqlite_cost = trace.finish();
        assert!(!sync_plan.complete);
        let exported_doc = sync_plan
            .changes
            .get(&work.work_id)
            .and_then(Option::as_ref)
            .expect("SyncRef incremental export must emit decision-changed task");
        assert_eq!(exported_doc.decisions.len(), 1);
        assert_eq!(exported_doc.decisions[0].id, dec.evidence);
        assert!(
            sync_plan.omissions.counts.is_empty(),
            "SyncRef export uses omission-free capture"
        );

        // Explicit Checkout export must still report exact omission counts.
        let checkout_plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::Checkout(None),
            )
            .unwrap();
        assert_eq!(
            checkout_plan.omissions.counts.get("references").copied(),
            Some(private_count)
        );
        assert_eq!(
            checkout_plan.omissions.counts.get("gate").copied(),
            Some(private_count)
        );
        assert_eq!(
            checkout_plan
                .changes
                .get(&work.work_id)
                .and_then(Option::as_ref),
            Some(exported_doc)
        );

        assert!(sqlite_cost.total.vm_steps > 0);
        sqlite_cost.total.vm_steps
    };

    let small_steps = measure(8);
    let large_steps = measure(150);
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "SyncRef notes-enabled decision-only export must not scale with 300 excluded private notes/gates: {small_steps} vs {large_steps}"
    );
}

#[test]
fn notes_enabled_decision_only_import_skips_restored_legacy_note_layers() {
    use crate::domain::{RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest};
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
    };

    let measure = |layers: usize| -> (u64, u64) {
        let project = ProjectId("decision-restored-layers-notes-on".into());
        let mut current = SqliteStore::open_in_memory().unwrap();
        let work = create_open(&mut current, &project, "Restored task with legacy notes");
        let work_id = work.work_id;

        // Stack `layers` distinct work_restored_records layers, each carrying one legacy note.
        for layer in 0..layers {
            let item = current.get_work_item(work_id).unwrap();
            current
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: item.revision,
                        session_id: SessionId("legacy/obs".into()),
                        summary: format!("Legacy restored note layer {layer}"),
                        refs: Vec::new(),
                        actor: crate::domain::non_holder_note_actor(actor("legacy/obs")),
                        idempotency_key: format!("legacy-note-{layer}"),
                        recorded_at: at(10 + layer as i64 * 10),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let snapshot = current
                .save_work_graph_snapshot(
                    &project,
                    &actor("saver"),
                    None,
                    crate::WorkGraphSnapshotDestinationKind::Stdout,
                    at(15 + layer as i64 * 10),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let mut next_store = SqliteStore::open_in_memory().unwrap();
            next_store
                .load_work_graph_snapshot(
                    &project,
                    &actor("loader"),
                    &serde_json::to_vec(&snapshot.document).unwrap(),
                    false,
                    at(16 + layer as i64 * 10),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            current = next_store;
        }
        let mut receiver = current;
        let restored_layers: i64 = receiver
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_restored_records WHERE work_id = ?1 AND note_count > 0",
                [work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored_layers, layers as i64);

        let recv_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("recv-restored".into()),
        };
        let prod_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("prod-restored".into()),
        };

        // Counted export must still report every legacy note omission and stay healthy.
        let counted = receiver
            .export_task_tree_with_options(&project, &recv_profile.options())
            .unwrap();
        assert_eq!(
            counted
                .omissions
                .counts
                .get("legacy note without original id")
                .copied(),
            Some(layers)
        );
        assert!(counted.tree.tasks[0].notes.is_empty());

        // Enroll both hosts on this restored task.
        let mut producer = SqliteStore::open_in_memory().unwrap();
        apply_tree(
            &mut producer,
            &project,
            &counted.tree,
            true,
            Some("prod-restored"),
            "prod-init-restored",
            500,
        )
        .unwrap();
        apply_tree(
            &mut receiver,
            &project,
            &counted.tree,
            true,
            Some("recv-restored"),
            "recv-init-restored",
            501,
        )
        .unwrap();

        let head = FolderHead {
            project_id: project.clone(),
            profile: recv_profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &receiver.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "d".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "d".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = receiver.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // Trigger local comparison_document on receiver by also recording a local decision,
        // while producer adds a distinct peer decision on the same restored task.
        let r_latest = receiver.get_work_item(work_id).unwrap();
        receiver
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: r_latest.revision,
                    session_id: SessionId("arch/recv".into()),
                    body: "Receiver local decision on restored task".into(),
                    actor: actor("arch/recv"),
                    idempotency_key: "restored-recv-dec".into(),
                    recorded_at: at(502),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        let p_latest = producer.get_work_item(work_id).unwrap();
        let peer_dec = producer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: p_latest.revision,
                    session_id: SessionId("arch/prod".into()),
                    body: "Peer decision admitted on restored task without reading legacy layers"
                        .into(),
                    actor: actor("arch/prod"),
                    idempotency_key: "restored-peer-dec".into(),
                    recorded_at: at(503),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_doc = producer
            .export_task_tree_with_options(&project, &prod_profile.options())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .next()
            .unwrap();

        // 1. Measure omission-free document capture directly.
        let r_item = receiver.get_work_item(work_id).unwrap();
        let cap_trace = crate::storage::work::cost::sqlite::start();
        let (cap_doc, _) =
            crate::storage::work::task_sync::capture::capture_document_without_omissions_on(
                &receiver.connection,
                r_item,
                true,
                recv_profile.origin_machine.as_deref(),
                true,
                &mut crate::task_sync::notes::NoteOmissions::default(),
            )
            .unwrap();
        let cap_cost = cap_trace.finish();
        assert!(cap_doc.notes.is_empty());
        assert_eq!(cap_doc.decisions.len(), 1);
        assert!(cap_cost.total.vm_steps > 0);

        // 2. Measure decision-only incremental import on the restored task (runs comparison_document + admission).
        let changes = std::collections::BTreeMap::from([(work_id, Some(late_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        let imp_trace = crate::storage::work::cost::sqlite::start();
        receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &recv_profile,
                    head: &head_id,
                    incoming: FolderSource {
                        commit: "e".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(504),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let imp_cost = imp_trace.finish();
        assert!(imp_cost.total.vm_steps > 0);

        let (found, _) = receiver
            .lookup_planning_decision(&project, work_id, &peer_dec.evidence)
            .unwrap()
            .expect("peer decision must be admitted on restored task");
        assert_eq!(
            found.body,
            "Peer decision admitted on restored task without reading legacy layers"
        );
        assert!(receiver.verify_all().unwrap().is_healthy());

        (cap_cost.total.vm_steps, imp_cost.total.vm_steps)
    };

    let (small_cap, small_imp) = measure(2);
    let (large_cap, large_imp) = measure(24);
    assert!(
        small_cap.abs_diff(large_cap) <= 100,
        "omission-free capture must not read legacy restored note layers: {small_cap} vs {large_cap}"
    );
    assert!(
        small_imp.abs_diff(large_imp) <= 300,
        "notes-enabled decision-only import must not scale with 24 restored legacy note layers: {small_imp} vs {large_imp}"
    );
}

#[test]
fn decision_only_import_skips_historical_witness_decodes_for_unchanged_notes_and_activity() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest,
        ReviseWorkRequest, WorkPlanningAuthority, WorkRevisionPatch,
    };
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
    };

    let measure = |title_edits: usize| -> (usize, u64) {
        let mut producer = SqliteStore::open_in_memory().unwrap();
        let mut receiver = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("decision-witness-fast-path".into());
        let work = create_open(&mut producer, &project, "Initial witness title");
        let work_id = work.work_id;
        let prod_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("prod-w".into()),
        };
        let recv_profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("recv-w".into()),
        };

        // Record ONE retained shareable note and ONE retained activity notice on the task.
        producer
            .record_work_observation(
                &RecordWorkObservationRequest {
                    status: false,
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: work.revision,
                    session_id: SessionId("obs/w".into()),
                    summary: "Retained shareable note across title edits".into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(actor("obs/w")),
                    idempotency_key: "witness-note-1".into(),
                    recorded_at: at(10),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let claim = producer
            .claim_work(
                &ClaimWorkRequest {
                    work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/w".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/w"),
                    idempotency_key: "witness-claim-1".into(),
                    claimed_at: at(11),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        producer
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: claim.run_id,
                    expected_work_revision: work.revision,
                    holder: claim.holder.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    reason: "done for sync".into(),
                    waiver_reason: Some("release for sync".into()),
                    actor: actor("coder/w"),
                    idempotency_key: "witness-release-1".into(),
                    released_at: at(12),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        let initial_tree = producer
            .export_task_tree_with_options(&project, &prod_profile.options())
            .unwrap()
            .tree;
        assert_eq!(initial_tree.tasks[0].notes.len(), 1);
        assert_eq!(initial_tree.tasks[0].activity.len(), 1);
        apply_tree(
            &mut receiver,
            &project,
            &initial_tree,
            true,
            Some("recv-w"),
            "recv-init-w",
            20,
        )
        .unwrap();

        // Sync `title_edits` planning updates so `work_task_sync_shared_identity_members`
        // holds `title_edits + 1` historical planning records carrying the same unchanged
        // shared note and activity notice.
        for i in 0..title_edits {
            let latest = producer.get_work_item(work_id).unwrap();
            producer
                .revise_work(
                    &ReviseWorkRequest {
                        work_id,
                        expected_revision: latest.revision,
                        authority: WorkPlanningAuthority::Project,
                        patch: WorkRevisionPatch {
                            title: Some(format!("Edited title {i:03}")),
                            ..WorkRevisionPatch::default()
                        },
                        actor: actor("arch/w"),
                        idempotency_key: format!("witness-title-{i}"),
                        updated_at: at(30 + i as i64 * 2),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let tree = producer
                .export_task_tree_with_options(&project, &prod_profile.options())
                .unwrap()
                .tree;
            apply_tree(
                &mut receiver,
                &project,
                &tree,
                true,
                Some("recv-w"),
                &format!("recv-title-{i}"),
                31 + i as i64 * 2,
            )
            .unwrap();
        }

        let witness_rows: i64 = receiver
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_task_sync_shared_identity_members WHERE work_id = ?1",
                [work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(witness_rows >= (title_edits as i64 + 1) * 2);

        let head = FolderHead {
            project_id: project.clone(),
            profile: recv_profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &receiver.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "f".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "f".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = receiver.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // Producer now adds ONLY one decision while keeping the retained note and activity unchanged.
        let latest = producer.get_work_item(work_id).unwrap();
        let dec = producer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/w".into()),
                    body: "Late decision without re-reading historical title baselines".into(),
                    actor: actor("arch/w"),
                    idempotency_key: "witness-dec-1".into(),
                    recorded_at: at(500),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let late_doc = producer
            .export_task_tree_with_options(&project, &prod_profile.options())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .next()
            .unwrap();

        // Negative integrity check: mutating the retained note body must still be refused!
        let mut tampered_doc = late_doc.clone();
        tampered_doc.notes[0].body = "Tampered retained note body".into();
        let tampered_changes = std::collections::BTreeMap::from([(work_id, Some(tampered_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();
        let tampered_outcome = receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &recv_profile,
                    head: &head_id,
                    incoming: FolderSource {
                        commit: "1".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &tampered_changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: true,
                    now: at(501),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        assert_eq!(
            tampered_outcome.result.tasks[0].status,
            crate::storage::TaskSyncTaskStatus::Refused
        );
        assert_eq!(
            tampered_outcome.result.tasks[0].reason.as_deref(),
            Some("shared_identity")
        );

        // Now measure valid decision-only import with unchanged note + activity.
        let changes = std::collections::BTreeMap::from([(work_id, Some(late_doc))]);
        crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES.with(|c| c.set(0));
        let trace = crate::storage::work::cost::sqlite::start();
        receiver
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &recv_profile,
                    head: &head_id,
                    incoming: FolderSource {
                        commit: "2".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(502),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let cost = trace.finish();
        let decodes = crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES
            .with(std::cell::Cell::get);

        let (found, _) = receiver
            .lookup_planning_decision(&project, work_id, &dec.evidence)
            .unwrap()
            .expect("decision admitted");
        assert_eq!(
            found.body,
            "Late decision without re-reading historical title baselines"
        );
        assert!(cost.total.vm_steps > 0);
        (decodes, cost.total.vm_steps)
    };

    let (small_decodes, small_steps) = measure(2);
    let (large_decodes, large_steps) = measure(24);
    assert_eq!(small_decodes, 0);
    assert_eq!(large_decodes, 0);
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "decision-only import with unchanged note+activity must not scale with 24 historical baselines: {small_steps} vs {large_steps}"
    );
}

#[test]
fn unaliased_notes_off_decision_sync_ref_export_skips_activity_event_replay() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest};
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderExportTarget, FolderHead, FolderHeadReason, FolderSource,
    };

    let measure = |claim_cycles: usize| -> (usize, u64) {
        let mut peer = SqliteStore::open_in_memory().unwrap();
        let mut store = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("decision-unaliased-sync-ref".into());
        let work = create_open(&mut peer, &project, "Unaliased claim/release churn");
        let work_id = work.work_id;
        let peer_profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("peer-ua".into()),
        };
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };

        // Peer publishes a retained peer activity notice so `activity` is NON-EMPTY
        // on the unaliased notes-off receiver even though this host has never
        // published any local episode.
        let peer_claim = peer
            .claim_work(
                &ClaimWorkRequest {
                    work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/peer-ua".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/peer-ua"),
                    idempotency_key: "ua-peer-claim".into(),
                    claimed_at: at(1),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        peer.release_work(
            &ReleaseWorkRequest {
                work_id,
                run_id: peer_claim.run_id,
                expected_work_revision: work.revision,
                holder: peer_claim.holder.clone(),
                claim_id: peer_claim.claim_id,
                claim_fence: peer_claim.fence,
                reason: "peer release".into(),
                waiver_reason: Some("peer handoff".into()),
                actor: actor("coder/peer-ua"),
                idempotency_key: "ua-peer-release".into(),
                released_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

        // Enroll baseline on the unaliased notes-off host WITH the retained peer activity notice.
        let initial = peer
            .export_task_tree_with_options(&project, &peer_profile.options())
            .unwrap()
            .tree;
        assert_eq!(initial.tasks[0].activity.len(), 1);
        apply_tree(&mut store, &project, &initial, false, None, "ua-enroll", 5).unwrap();

        // Accumulate `claim_cycles` claim + release boundary cycles (no retained activity).
        for i in 0..claim_cycles {
            let latest = store.get_work_item(work_id).unwrap();
            let claim = store
                .claim_work(
                    &ClaimWorkRequest {
                        work_id,
                        expected_run_id: latest.active_run_id,
                        expected_work_revision: latest.revision,
                        holder: SessionId(format!("coder/ua-{i}")),
                        ttl_seconds: 3600,
                        actor: actor(&format!("coder/ua-{i}")),
                        idempotency_key: format!("ua-claim-{i}"),
                        claimed_at: at(10 + i as i64 * 4),
                        recovery_reason: None,
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .release_work(
                    &ReleaseWorkRequest {
                        work_id,
                        run_id: claim.run_id,
                        expected_work_revision: latest.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        reason: format!("release {i}"),
                        waiver_reason: Some("release cycle".into()),
                        actor: actor(&format!("coder/ua-{i}")),
                        idempotency_key: format!("ua-release-{i}"),
                        released_at: at(11 + i as i64 * 4),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "3".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "3".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let latest = store.get_work_item(work_id).unwrap();
        let dec = store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/ua".into()),
                    body: "Unaliased notes-off decision export skips activity replay".into(),
                    actor: actor("arch/ua"),
                    idempotency_key: "ua-dec".into(),
                    recorded_at: at(500),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        let holds = std::collections::BTreeSet::new();
        crate::storage::work::task_sync::activity::ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
        let trace = crate::storage::work::cost::sqlite::start();
        let plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::SyncRef(&holds),
            )
            .unwrap();
        let cost = trace.finish();
        let visits = crate::storage::work::task_sync::activity::ACTIVITY_EVENT_VISITS
            .with(std::cell::Cell::get);

        let doc = plan
            .changes
            .get(&work_id)
            .and_then(Option::as_ref)
            .expect("decision-changed task exported");
        assert_eq!(
            doc.activity.len(),
            1,
            "retained peer activity notice must be preserved"
        );
        assert!(doc.activity.contains_key("peer-ua"));
        assert_eq!(doc.decisions.len(), 1);
        assert_eq!(doc.decisions[0].id, dec.evidence);
        assert!(cost.total.vm_steps > 0);
        (visits, cost.total.vm_steps)
    };

    let (small_visits, small_steps) = measure(2);
    let (large_visits, large_steps) = measure(24);
    assert_eq!(small_visits, 0);
    assert_eq!(large_visits, 0);
    assert!(
        small_steps.abs_diff(large_steps) <= 300,
        "unaliased notes-off SyncRef decision export must not replay 24 claim/release cycles: {small_steps} vs {large_steps}"
    );
}

#[test]
fn native_planning_edit_refuses_when_growing_decision_bearing_task_past_file_limit() {
    use crate::domain::{
        RecordWorkPlanningDecisionRequest, ReviseWorkRequest, WorkPlanningAuthority,
        WorkRevisionPatch,
    };

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("decision-edit-size-invariant".into());
    let work = create_open(&mut store, &project, "Short title");
    let work_id = work.work_id;
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();

    // Seed 16 setup decisions in one transaction near the 1 MiB file limit.
    store
        .seed_native_decisions_for_budget_test(
            &project,
            work_id,
            16,
            "SZ",
            'D',
            60 * 1024,
            &actor("arch/sz"),
            at(10),
        )
        .unwrap();
    // Top off to leave only a small headroom (< 400 bytes) under 1 MiB.
    let current_len = crate::task_sync::pretty(&store.export_task_tree(&project).unwrap().tasks[0])
        .unwrap()
        .len();
    assert!(current_len <= limit);
    if limit - current_len > 500 {
        let pad_len = (limit - current_len).saturating_sub(420);
        if pad_len > 32 {
            let latest = store.get_work_item(work_id).unwrap();
            let _ = store.record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/sz".into()),
                    body: "P".repeat(pad_len.min(crate::domain::MAX_WORK_NOTE_BYTES)),
                    actor: actor("arch/sz"),
                    idempotency_key: "sz-dec-topoff".into(),
                    recorded_at: at(100),
                },
                &crate::DevelopmentNoopRedactor,
            );
        }
    }
    let before_export = store.export_task_tree(&project).unwrap();
    let before_len = crate::task_sync::pretty(&before_export.tasks[0])
        .unwrap()
        .len();
    assert!(before_len <= limit);
    let headroom = limit - before_len;
    assert!(headroom < 1024, "expected tight headroom, got {headroom}");

    // A native planning edit that exceeds the remaining headroom must be refused
    // BEFORE persisting, keeping the immutable decision set publishable.
    let latest = store.get_work_item(work_id).unwrap();
    let oversized_outcome = "X".repeat(headroom + 200);
    let err = store
        .revise_work(
            &ReviseWorkRequest {
                work_id,
                expected_revision: latest.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    outcome: Some(oversized_outcome),
                    ..WorkRevisionPatch::default()
                },
                actor: actor("arch/sz"),
                idempotency_key: "sz-oversized-edit".into(),
                updated_at: at(101),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("native edit growing decision-bearing task past 1 MiB must refuse");
    assert!(
        err.to_string().contains("sync limit"),
        "expected sync limit refusal, got: {err}"
    );
    // Item and export remain unchanged and publishable within MAX_FILE_BYTES.
    assert_eq!(
        store.get_work_item(work_id).unwrap().revision,
        latest.revision
    );
    let after_len = crate::task_sync::pretty(&store.export_task_tree(&project).unwrap().tasks[0])
        .unwrap()
        .len();
    assert_eq!(after_len, before_len);
    assert!(after_len <= limit);

    // Native cancellation (`--cancel`) with an oversized disposal reason must also
    // refuse BEFORE persisting, leaving the task Open and publishable.
    let cancel_err = store
        .dispose_work(
            &crate::domain::DisposeWorkRequest {
                work_id,
                expected_work_revision: latest.revision,
                disposition: crate::domain::WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "C".repeat(headroom + 512),
                actor: actor("arch/sz"),
                idempotency_key: "sz-oversized-cancel".into(),
                disposed_at: at(102),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("native cancel growing decision-bearing task past 1 MiB must refuse");
    assert!(
        cancel_err.to_string().contains("sync limit")
            && cancel_err.to_string().contains("restricted"),
        "expected sync limit + restricted recovery hint on cancel refusal, got: {cancel_err}"
    );
    assert_eq!(
        store.get_work_item(work_id).unwrap().lifecycle,
        crate::WorkLifecycle::Open
    );

    // Import into a second store via `import_task_tree` (selected addition:
    // `WorkOrigin::Local` + `IMPORT_TOOL`, decisions held ONLY in `ImportOrigin`,
    // zero native `work_planning_decisions` and zero `work_task_sync_note_first_admissions`).
    let exported_tree = store.export_task_tree(&project).unwrap();
    let mut selected = SqliteStore::open_in_memory().unwrap();
    selected
        .import_task_tree(&project, &actor("importer"), &exported_tree, false, at(103))
        .unwrap();
    let sel_item = selected.get_work_item(work_id).unwrap();
    assert_eq!(sel_item.origin, crate::WorkOrigin::Local);
    let sel_native_count: i64 = selected
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_feed_heads WHERE feed_kind = 'work_planning_decision' AND feed_id = ?1 AND position > 0",
            [work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let sel_admitted_count: i64 = selected
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_task_sync_note_first_admissions WHERE work_id = ?1",
            [work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sel_native_count, 0);
    assert_eq!(sel_admitted_count, 0);
    let sel_err = selected
        .revise_work(
            &ReviseWorkRequest {
                work_id,
                expected_revision: sel_item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    outcome: Some("Y".repeat(headroom + 200)),
                    ..WorkRevisionPatch::default()
                },
                actor: actor("arch/sel"),
                idempotency_key: "sel-oversized-edit".into(),
                updated_at: at(104),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err(
            "origin-only WorkOrigin::Local decision-bearing task must enforce 1 MiB budget",
        );
    assert!(sel_err.to_string().contains("sync limit"));

    // Labeling the tight-headroom decision-bearing task `restricted` remains allowed
    // as a documented recovery action even when adding the label would exceed 1 MiB.
    selected
        .revise_work(
            &ReviseWorkRequest {
                work_id,
                expected_revision: sel_item.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(vec!["restricted".into()]),
                    ..WorkRevisionPatch::default()
                },
                actor: actor("arch/sel"),
                idempotency_key: "sel-mark-restricted".into(),
                updated_at: at(105),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect("marking tight-headroom decision-bearing task restricted must succeed");

    // Growing `outcome` while restricted is allowed, but removing `restricted`
    // afterwards must NOT qualify as a "non-growing edit" shrink — it discloses
    // previously withheld decisions and must refuse when exceeding 1 MiB.
    let sel_restricted = selected.get_work_item(work_id).unwrap();
    selected
        .revise_work(
            &ReviseWorkRequest {
                work_id,
                expected_revision: sel_restricted.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    outcome: Some("R".repeat(4096)),
                    ..WorkRevisionPatch::default()
                },
                actor: actor("arch/sel"),
                idempotency_key: "sel-grow-while-restricted".into(),
                updated_at: at(106),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect("growing outcome while restricted must succeed");
    let sel_grown = selected.get_work_item(work_id).unwrap();
    let unrestrict_err = selected
        .revise_work(
            &ReviseWorkRequest {
                work_id,
                expected_revision: sel_grown.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    labels: Some(Vec::new()),
                    ..WorkRevisionPatch::default()
                },
                actor: actor("arch/sel"),
                idempotency_key: "sel-oversized-unrestrict".into(),
                updated_at: at(107),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("unrestricting decision-bearing task past 1 MiB must refuse");
    assert!(
        unrestrict_err.to_string().contains("sync limit"),
        "expected sync limit refusal on oversized unrestriction, got: {unrestrict_err}"
    );
    assert!(
        crate::task_sync::notes::restricted(&selected.get_work_item(work_id).unwrap().labels),
        "refused unrestriction must keep the restricted label intact"
    );

    // On the original store, a short cancellation reason that fits within headroom
    // succeeds and exports cleanly within MAX_FILE_BYTES.
    if headroom > 64 {
        store
            .dispose_work(
                &crate::domain::DisposeWorkRequest {
                    work_id,
                    expected_work_revision: latest.revision,
                    disposition: crate::domain::WorkDisposition::Cancelled,
                    replacement_id: None,
                    reason: "ok".into(),
                    actor: actor("arch/sz"),
                    idempotency_key: "sz-short-cancel".into(),
                    disposed_at: at(108),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .expect("short cancel within remaining headroom must succeed");
        let cancelled_doc = &store.export_task_tree(&project).unwrap().tasks[0];
        assert_eq!(cancelled_doc.disposal_reason.as_deref(), Some("ok"));
        assert!(crate::task_sync::pretty(cancelled_doc).unwrap().len() <= limit);
    }
}

#[test]
fn shareable_claim_and_notes_on_growth_refuse_before_exceeding_decision_file_limit() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkObservationRequest, RecordWorkPlanningDecisionRequest,
    };

    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();

    // 1. Aliased notes-off task filled close to 1 MiB before first claim:
    // a shareable claim must refuse before committing so SyncRef export stays <= 1 MiB.
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("decision-claim-size-invariant".into());
    let work = create_open(&mut store, &project, "Claim size invariant");
    let work_id = work.work_id;
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-claim-sz".into()),
    };
    let initial = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree;
    apply_tree(
        &mut store,
        &project,
        &initial,
        false,
        Some("box-claim-sz"),
        "claim-sz-init",
        5,
    )
    .unwrap();

    store
        .seed_native_decisions_for_budget_test(
            &project,
            work_id,
            16,
            "CSZ",
            'D',
            60 * 1024,
            &actor("arch/csz"),
            at(10),
        )
        .unwrap();
    let current_len = crate::task_sync::pretty(
        &store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    if limit - current_len > 300 {
        let pad_len = (limit - current_len).saturating_sub(260);
        if pad_len > 32 {
            let latest = store.get_work_item(work_id).unwrap();
            let _ = store.record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/csz".into()),
                    body: "P".repeat(pad_len.min(crate::domain::MAX_WORK_NOTE_BYTES)),
                    actor: actor("arch/csz"),
                    idempotency_key: "csz-dec-topoff".into(),
                    recorded_at: at(90),
                },
                &crate::DevelopmentNoopRedactor,
            );
        }
    }
    let before_doc = &store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree
        .tasks[0];
    let before_len = crate::task_sync::pretty(before_doc).unwrap().len();
    assert!(before_len <= limit);
    assert!(
        limit - before_len < 220,
        "expected < 220 bytes headroom before claim, got {}",
        limit - before_len
    );

    let latest = store.get_work_item(work_id).unwrap();
    let claim_err = store
        .claim_work(
            &ClaimWorkRequest {
                work_id,
                expected_run_id: latest.active_run_id,
                expected_work_revision: latest.revision,
                holder: SessionId("coder/csz".into()),
                ttl_seconds: 3600,
                actor: actor("coder/csz"),
                idempotency_key: "csz-oversized-claim".into(),
                claimed_at: at(100),
                recovery_reason: None,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("shareable claim pushing decision-bearing task past 1 MiB must refuse");
    assert!(
        claim_err.to_string().contains("sync limit"),
        "expected sync limit refusal on claim, got: {claim_err}"
    );
    assert_eq!(
        store.get_work_item(work_id).unwrap().active_run_id,
        latest.active_run_id,
        "refused claim must roll back cleanly without mutating run binding"
    );
    let claim_count: i64 = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_claims WHERE work_id = ?1",
            [work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        claim_count, 0,
        "refused claim must roll back cleanly without creating a claim"
    );
    let after_len = crate::task_sync::pretty(
        &store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    assert_eq!(after_len, before_len);
    assert!(after_len <= limit);

    // 2. Notes-on task filled close to 1 MiB with decisions: a shareable ordinary
    // observation that would push the task file over 1 MiB must also refuse.
    let mut notes_on = SqliteStore::open_in_memory().unwrap();
    let p_on = ProjectId("decision-notes-on-size-invariant".into());
    let w_on = create_open(&mut notes_on, &p_on, "Notes-on size invariant");
    let w_on_id = w_on.work_id;
    let on_profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("box-notes-on".into()),
    };
    let on_init = notes_on
        .export_task_tree_with_options(&p_on, &on_profile.options())
        .unwrap()
        .tree;
    apply_tree(
        &mut notes_on,
        &p_on,
        &on_init,
        true,
        Some("box-notes-on"),
        "notes-on-init",
        5,
    )
    .unwrap();
    notes_on
        .seed_native_decisions_for_budget_test(
            &p_on,
            w_on_id,
            16,
            "NSZ",
            'D',
            60 * 1024,
            &actor("arch/nsz"),
            at(10),
        )
        .unwrap();
    let on_len = crate::task_sync::pretty(
        &notes_on
            .export_task_tree_with_options(&p_on, &on_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    if limit - on_len > 600 {
        let pad_len = (limit - on_len).saturating_sub(500);
        if pad_len > 32 {
            let latest = notes_on.get_work_item(w_on_id).unwrap();
            let _ = notes_on.record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: p_on.clone(),
                    work_id: w_on_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/nsz".into()),
                    body: "N".repeat(pad_len.min(crate::domain::MAX_WORK_NOTE_BYTES)),
                    actor: actor("arch/nsz"),
                    idempotency_key: "nsz-dec-topoff".into(),
                    recorded_at: at(90),
                },
                &crate::DevelopmentNoopRedactor,
            );
        }
    }
    let on_latest = notes_on.get_work_item(w_on_id).unwrap();
    let obs_err = notes_on
        .record_work_observation(
            &RecordWorkObservationRequest {
                project_id: p_on.clone(),
                work_id: w_on_id,
                expected_work_revision: on_latest.revision,
                session_id: SessionId("peer/nsz".into()),
                summary: "O".repeat(4096),
                refs: Vec::new(),
                status: false,
                actor: crate::domain::non_holder_note_actor(actor("peer/nsz")),
                idempotency_key: "nsz-oversized-obs".into(),
                recorded_at: at(100),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err(
            "shareable ordinary note pushing notes-on decision task past 1 MiB must refuse",
        );
    assert!(
        obs_err.to_string().contains("sync limit"),
        "expected sync limit refusal on notes-on observation, got: {obs_err}"
    );
    let on_after_len = crate::task_sync::pretty(
        &notes_on
            .export_task_tree_with_options(&p_on, &on_profile.options())
            .unwrap()
            .tree
            .tasks[0],
    )
    .unwrap()
    .len();
    assert!(on_after_len <= limit);
}

#[test]
fn decision_budget_and_import_skip_excluded_author_activity_history() {
    use crate::domain::{
        ClaimWorkRequest, DisposeWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest,
    };
    use crate::storage::FolderExportTarget;
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
    };

    let measure = |excluded_cycles: usize| -> (usize, u64, usize, u64, usize, u64, usize) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("excluded-act.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let mut peer = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("decision-excluded-actor-act".into());
        let work = create_open(&mut store, &project, "Excluded actor activity history");
        let work_id = work.work_id;
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-excl".into()),
        };

        let initial = store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut store,
            &project,
            &initial,
            false,
            Some("box-excl"),
            "excl-init-local",
            5,
        )
        .unwrap();
        apply_tree(
            &mut peer,
            &project,
            &initial,
            false,
            Some("box-peer"),
            "excl-init-peer",
            6,
        )
        .unwrap();

        // Locally valid actor whose attribution is excluded from sync (`C:\priv\bot` triggers author_exclusion).
        let excluded_actor = crate::ActorContext {
            actor_id: r"C:\priv\local-bot".into(),
            actor_kind: "agent".into(),
            assurance: crate::domain::AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(SessionId("bot/excl".into())),
            source_tool: Some("test".into()),
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "excluded cycle".into(),
        };
        assert!(crate::task_sync::notes::author_exclusion(&excluded_actor.actor_id).is_some());

        for i in 0..excluded_cycles {
            let latest = store.get_work_item(work_id).unwrap();
            let claim = store
                .claim_work(
                    &ClaimWorkRequest {
                        work_id,
                        expected_run_id: latest.active_run_id,
                        expected_work_revision: latest.revision,
                        holder: SessionId("bot/excl".into()),
                        ttl_seconds: 3600,
                        actor: excluded_actor.clone(),
                        idempotency_key: format!("excl-claim-{i}"),
                        claimed_at: at(10 + i as i64 * 4),
                        recovery_reason: None,
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            store
                .release_work(
                    &ReleaseWorkRequest {
                        work_id,
                        run_id: claim.run_id,
                        expected_work_revision: latest.revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        reason: format!("excl release {i}"),
                        waiver_reason: Some("excl handoff".into()),
                        actor: excluded_actor.clone(),
                        idempotency_key: format!("excl-release-{i}"),
                        released_at: at(11 + i as i64 * 4),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        assert!(store.verify_all().unwrap().is_healthy());

        // Seed a folder head so aliased SyncRef export and delta import run on the real incremental path.
        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "4".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "4".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // 1. Measure decision authoring total event decodes & VM steps.
        let latest = store.get_work_item(work_id).unwrap();
        crate::storage::work::WORK_EVENT_DECODE_COUNT.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/excl".into()),
                    body: "Authoring skips excluded-actor activity history".into(),
                    actor: actor("arch/excl"),
                    idempotency_key: "excl-author-dec".into(),
                    recorded_at: at(500),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let author_cost = crate::storage::work::cost::finish();
        let author_decodes =
            crate::storage::work::WORK_EVENT_DECODE_COUNT.with(std::cell::Cell::get);
        let author_steps = author_cost["total"]["sql"]
            .get("max_shareable_activity_pos")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0)
            + author_cost["total"]["sql"]
                .get("budget_activity_run_events")
                .and_then(|entry| entry["vm_steps"].as_u64())
                .unwrap_or(0);
        assert!(author_steps > 0);

        // 2. Measure aliased omission-free SyncRef export total event decodes & VM steps.
        let holds = std::collections::BTreeSet::new();
        crate::storage::work::WORK_EVENT_DECODE_COUNT.with(|c| c.set(0));
        crate::storage::work::cost::start();
        let sync_plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::SyncRef(&holds),
            )
            .unwrap();
        let export_cost = crate::storage::work::cost::finish();
        let export_decodes =
            crate::storage::work::WORK_EVENT_DECODE_COUNT.with(std::cell::Cell::get);
        let export_steps = export_cost["total"]["sql"]
            .get("max_shareable_activity_pos")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0)
            + export_cost["total"]["sql"]
                .get("activity_events")
                .and_then(|entry| entry["vm_steps"].as_u64())
                .unwrap_or(0);
        assert!(export_steps > 0);
        assert!(
            sync_plan
                .changes
                .get(&work_id)
                .and_then(Option::as_ref)
                .is_some_and(|doc| doc.decisions.len() == 1 && doc.activity.is_empty()),
            "SyncRef export must include decision and omit excluded-actor activity"
        );

        // Verify counted Checkout export still reports excluded-actor activity omissions.
        let checkout_plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::Checkout(None),
            )
            .unwrap();
        assert!(
            checkout_plan
                .activity_omissions
                .counts
                .values()
                .sum::<usize>()
                >= excluded_cycles,
            "counted Checkout export must still report excluded-actor activity omissions: {:?}",
            checkout_plan.activity_omissions
        );

        // 3. Measure aliased decision-only incremental import + validate_native_echoes
        // + recapture total event decodes & VM steps when the incoming task ALSO carries
        // a peer-owned activity notice alongside the late decision.
        let peer_profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-peer".into()),
        };
        let p_latest = peer.get_work_item(work_id).unwrap();
        let p_claim = peer
            .claim_work(
                &ClaimWorkRequest {
                    work_id,
                    expected_run_id: p_latest.active_run_id,
                    expected_work_revision: p_latest.revision,
                    holder: SessionId("coder/peer".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/peer"),
                    idempotency_key: "excl-peer-claim".into(),
                    claimed_at: at(498),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        peer.release_work(
            &ReleaseWorkRequest {
                work_id,
                run_id: p_claim.run_id,
                expected_work_revision: p_latest.revision,
                holder: p_claim.holder.clone(),
                claim_id: p_claim.claim_id,
                claim_fence: p_claim.fence,
                reason: "peer release".into(),
                waiver_reason: Some("peer handoff".into()),
                actor: actor("coder/peer"),
                idempotency_key: "excl-peer-release".into(),
                released_at: at(499),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
        let p_latest = peer.get_work_item(work_id).unwrap();
        let peer_dec = peer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: p_latest.revision,
                    session_id: SessionId("arch/peer".into()),
                    body: "Peer decision import skips excluded-actor activity history".into(),
                    actor: actor("arch/peer"),
                    idempotency_key: "excl-peer-dec".into(),
                    recorded_at: at(501),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let peer_doc = peer
            .export_task_tree_with_options(&project, &peer_profile.options())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .next()
            .unwrap();
        assert!(
            !peer_doc.activity.is_empty(),
            "incoming peer document must carry peer-owned activity to exercise validate_native_echoes"
        );
        let changes = std::collections::BTreeMap::from([(work_id, Some(peer_doc))]);
        let empty_shared = std::collections::BTreeMap::new();
        let empty_discarded = std::collections::BTreeSet::new();
        let empty_written = std::collections::BTreeMap::new();
        let empty_memories = std::collections::BTreeMap::new();
        let empty_mem_opts = std::collections::BTreeMap::new();

        crate::storage::work::WORK_EVENT_DECODE_COUNT.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .apply_task_sync_folder_delta_with_confirmation(
                &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                    project: &project,
                    actor: &actor("importer"),
                    profile: &profile,
                    head: &head_id,
                    incoming: FolderSource {
                        commit: "5".repeat(40),
                        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                        task_count: 1,
                        task_bytes: 0,
                    },
                    changes: &changes,
                    shared: &empty_shared,
                    discarded: &empty_discarded,
                    written: &empty_written,
                    memories: &empty_memories,
                    memory_options: &empty_mem_opts,
                    dry_run: false,
                    now: at(502),
                },
                None,
                crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
                false,
                None,
                &std::collections::BTreeMap::new(),
                None,
                &std::collections::BTreeMap::new(),
                &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
                |_| Ok::<(), StoreError>(()),
            )
            .unwrap();
        let imp_cost = crate::storage::work::cost::finish();
        let imp_decodes = crate::storage::work::WORK_EVENT_DECODE_COUNT.with(std::cell::Cell::get);
        let probe_steps = imp_cost["total"]["sql"]
            .get("probe_activity_echoes")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            probe_steps > 0,
            "validate_native_echoes must run keyed probe_activity_echoes: {imp_cost}"
        );
        let imp_steps = probe_steps
            + imp_cost["total"]["sql"]
                .get("budget_activity_run_events")
                .and_then(|entry| entry["vm_steps"].as_u64())
                .unwrap_or(0)
            + imp_cost["total"]["sql"]
                .get("activity_events")
                .and_then(|entry| entry["vm_steps"].as_u64())
                .unwrap_or(0);
        assert!(imp_steps > 0);
        assert!(
            store
                .lookup_planning_decision(&project, work_id, &peer_dec.evidence)
                .unwrap()
                .is_some()
        );

        // 4. Cancelling the task with excluded-actor history still exports disposal_reason
        // in O(1) decodes on the omission-free SyncRef path.
        let latest = store.get_work_item(work_id).unwrap();
        store
            .dispose_work(
                &DisposeWorkRequest {
                    work_id,
                    expected_work_revision: latest.revision,
                    disposition: crate::domain::WorkDisposition::Cancelled,
                    replacement_id: None,
                    reason: "cancelled after excluded cycles".into(),
                    actor: excluded_actor,
                    idempotency_key: "excl-cancel".into(),
                    disposed_at: at(503),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        crate::storage::work::WORK_EVENT_DECODE_COUNT.with(|c| c.set(0));
        let cancel_plan = store
            .plan_task_sync_folder_export_with_confirmation(
                &project,
                &profile,
                false,
                None,
                FolderExportTarget::SyncRef(&holds),
            )
            .unwrap();
        let cancel_decodes =
            crate::storage::work::WORK_EVENT_DECODE_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            cancel_plan
                .changes
                .get(&work_id)
                .and_then(Option::as_ref)
                .and_then(|doc| doc.disposal_reason.as_deref()),
            Some("cancelled after excluded cycles")
        );

        // Verify repair rebuilds `shareable` / `episode_shareable` identically and passes verify_all.
        drop(store);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        let shareable_rows: i64 = reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_activity_events WHERE work_id = ?1 AND shareable = 1",
                [work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(shareable_rows, 0);

        (
            author_decodes,
            author_steps,
            export_decodes,
            export_steps,
            imp_decodes,
            imp_steps,
            cancel_decodes,
        )
    };

    let (s_ad, s_as, s_ed, s_es, s_id, s_is, s_cd) = measure(2);
    let (l_ad, l_as, l_ed, l_es, l_id, l_is, l_cd) = measure(24);
    assert_eq!(s_ad, 0);
    assert_eq!(l_ad, 0);
    assert_eq!(s_ed, 0);
    assert_eq!(l_ed, 0);
    assert_eq!(s_id, 0);
    assert_eq!(l_id, 0);
    assert_eq!(
        s_cd, 1,
        "SyncRef cancelled export must decode only latest disposal event"
    );
    assert_eq!(
        l_cd, 1,
        "SyncRef cancelled export must decode only latest disposal event"
    );
    assert_eq!(
        s_as, l_as,
        "authoring budget_activity_run_events VM steps must stay identical across 24 excluded-actor cycles: {s_as} vs {l_as}"
    );
    assert_eq!(
        s_es, l_es,
        "SyncRef export activity_events VM steps must stay identical across 24 excluded-actor cycles: {s_es} vs {l_es}"
    );
    assert_eq!(
        s_is, l_is,
        "import budget+recapture VM steps must stay identical across 24 excluded-actor cycles: {s_is} vs {l_is}"
    );
}

#[test]
fn prospective_import_reserves_local_started_activity_closure() {
    use crate::domain::{ClaimWorkRequest, RecordWorkPlanningDecisionRequest};
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
    };

    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let project = ProjectId("decision-import-close-reserve".into());
    let mut producer = SqliteStore::open_in_memory().unwrap();
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    let work = create_open(&mut producer, &project, "Close reserve task");
    let work_id = work.work_id;

    let prod_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-prod".into()),
    };
    let recv_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-recv".into()),
    };

    let init_tree = producer
        .export_task_tree_with_options(&project, &prod_profile.options())
        .unwrap()
        .tree;
    apply_tree(
        &mut producer,
        &project,
        &init_tree,
        false,
        Some("box-prod"),
        "cr-init-prod",
        5,
    )
    .unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &init_tree,
        false,
        Some("box-recv"),
        "cr-init-recv",
        6,
    )
    .unwrap();

    // Receiver independently claims the task (Started episode, state_revision = 1).
    let r_latest = receiver.get_work_item(work_id).unwrap();
    receiver
        .claim_work(
            &ClaimWorkRequest {
                work_id,
                expected_run_id: r_latest.active_run_id,
                expected_work_revision: r_latest.revision,
                holder: SessionId("coder/recv".into()),
                ttl_seconds: 3600,
                actor: actor("coder/recv"),
                idempotency_key: "cr-recv-claim".into(),
                claimed_at: at(10),
                recovery_reason: None,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let head = FolderHead {
        project_id: project.clone(),
        profile: recv_profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(
            &receiver.connection,
            &project,
        )
        .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = receiver.begin_work_mutation().unwrap();
    let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Measure exact bytes of receiver's Started notice vs closed notice when merged.
    let recv_activity = receiver
        .export_task_tree_with_options(&project, &recv_profile.options())
        .unwrap()
        .tree
        .tasks[0]
        .activity
        .clone();
    assert_eq!(recv_activity.len(), 1);

    // Seed producer with decisions in one transaction so the merged doc with `Started` fits by 1 byte
    // (<= limit), while closing `Started -> Abandoned` (state_revision=10) exceeds limit.
    producer
        .seed_native_decisions_for_budget_test(
            &project,
            work_id,
            16,
            "CR",
            'D',
            60 * 1024,
            &actor("arch/prod"),
            at(20),
        )
        .unwrap();
    let mut probe_doc = producer
        .export_task_tree_with_options(&project, &prod_profile.options())
        .unwrap()
        .tree
        .tasks[0]
        .clone();
    probe_doc.activity = recv_activity.clone();
    let cur_with_started = crate::task_sync::pretty(&probe_doc).unwrap().len();
    assert!(cur_with_started < limit);

    // Add a precisely sized final decision so merged-with-Started == limit - 1
    // (fits if unreserved, overflows by +2 bytes once Started->Abandoned + rev=10 is reserved).
    let sample_overhead = {
        let mut d = probe_doc.clone();
        d.decisions.push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::mint(),
            body: String::new(),
            author: SharedActor::from_actor(&actor("arch/prod")),
            recorded_at: at(99),
        });
        crate::task_sync::pretty(&d).unwrap().len() - cur_with_started
    };
    let target_body_len = (limit - 1).saturating_sub(cur_with_started + sample_overhead);
    assert!(
        target_body_len > 0 && target_body_len <= crate::domain::MAX_WORK_NOTE_BYTES,
        "unexpected target_body_len={target_body_len}"
    );
    let latest = producer.get_work_item(work_id).unwrap();
    producer
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: latest.revision,
                session_id: SessionId("arch/prod".into()),
                body: "Z".repeat(target_body_len),
                actor: actor("arch/prod"),
                idempotency_key: "cr-dec-exact".into(),
                recorded_at: at(99),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    let incoming_doc = producer
        .export_task_tree_with_options(&project, &prod_profile.options())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    let mut check_started = incoming_doc.clone();
    check_started.activity = recv_activity;
    let started_len = crate::task_sync::pretty(&check_started).unwrap().len();
    assert!(
        started_len <= limit,
        "expected unreserved merged doc to fit <= {limit}, got {started_len}"
    );
    let mut check_closed = check_started;
    let recv_item_for_close = receiver.get_work_item(work_id).unwrap();
    crate::storage::work::task_sync::shared::reserve_current_local_activity_closure(
        &receiver.connection,
        &recv_item_for_close,
        &mut check_closed.activity,
    )
    .unwrap();
    let closed_len = crate::task_sync::pretty(&check_closed).unwrap().len();
    assert!(
        closed_len > limit,
        "expected reserved closed doc to exceed {limit}, got {closed_len}"
    );

    let changes = std::collections::BTreeMap::from([(work_id, Some(incoming_doc))]);
    let empty_shared = std::collections::BTreeMap::new();
    let empty_discarded = std::collections::BTreeSet::new();
    let empty_written = std::collections::BTreeMap::new();
    let empty_memories = std::collections::BTreeMap::new();
    let empty_mem_opts = std::collections::BTreeMap::new();
    let apply = receiver
        .apply_task_sync_folder_delta_with_confirmation(
            &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                project: &project,
                actor: &actor("importer"),
                profile: &recv_profile,
                head: &head_id,
                incoming: FolderSource {
                    commit: "b".repeat(40),
                    inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                    task_count: 1,
                    task_bytes: 0,
                },
                changes: &changes,
                shared: &empty_shared,
                discarded: &empty_discarded,
                written: &empty_written,
                memories: &empty_memories,
                memory_options: &empty_mem_opts,
                dry_run: false,
                now: at(100),
            },
            None,
            crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
            false,
            None,
            &std::collections::BTreeMap::new(),
            None,
            &std::collections::BTreeMap::new(),
            &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
            |_| Ok::<(), StoreError>(()),
        )
        .unwrap();
    assert!(
        apply.head.pending.contains_key(&work_id)
            && apply.result.tasks.iter().any(|task| task.task == work_id
                && task.reason.as_deref() == Some("decision_size_limit")),
        "prospective import must hold with decision_size_limit when closing Started local episode would exceed 1 MiB: pending={:?}, result={:?}",
        apply.head.pending,
        apply.result
    );
}

#[test]
fn bounded_folder_head_profile_and_released_activity_witness_scaling() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkPlanningDecisionRequest, ReleaseWorkRequest, ReviseWorkRequest,
        WorkPlanningAuthority, WorkRevisionPatch,
    };
    use crate::storage::work::task_sync::folder_head::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
    };

    // 1. Folder head profile lookup (`latest_profile_on`) stays O(1) regardless of
    // how many unrelated tasks are embedded in `FolderHead.exported`.
    let measure_head_profile = |exported_count: usize| -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("head-profile.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-head-profile-scaling".into());
        let work = create_open(&mut store, &project, "Head profile task");
        let work_id = work.work_id;
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-hp".into()),
        };
        let mut exported = std::collections::BTreeMap::new();
        for _ in 0..exported_count {
            exported.insert(WorkId::new(), Some("a".repeat(40)));
        }
        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: exported_count as u64,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "c".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: exported_count as u64,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "c".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported,
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        let latest = store.get_work_item(work_id).unwrap();
        crate::storage::work::cost::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/hp".into()),
                    body: "Profile lookup skips FolderHead JSON decode".into(),
                    actor: actor("arch/hp"),
                    idempotency_key: "hp-dec".into(),
                    recorded_at: at(50),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        let steps = cost["total"]["sql"]
            .get("latest_folder_head_profile")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(steps > 0, "expected latest_folder_head_profile SQL: {cost}");

        drop(store);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        steps
    };
    let hp_small = measure_head_profile(1);
    let hp_large = measure_head_profile(200);
    assert_eq!(
        hp_small, hp_large,
        "latest_folder_head_profile VM steps must stay identical across 1 vs 200 exported tasks: {hp_small} vs {hp_large}"
    );

    // 2. Peer releasing an already-shared episode alongside a late decision after
    // 2 vs 20 intervening title-only revisions incurs 0 full TaskDocument witness
    // decodes and constant SQLite VM steps on `work_task_sync_activity_witnesses`.
    let measure_released_witness = |title_revisions: usize| -> (usize, u64) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("act-witness.db");
        let mut peer = SqliteStore::open_in_memory().unwrap();
        let mut recv = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-act-witness-scaling".into());
        let work = create_open(&mut peer, &project, "Activity witness task");
        let work_id = work.work_id;
        let peer_profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-peer-aw".into()),
        };

        // Peer claims task (Started, rev 1) and syncs to receiver.
        let p_claim = peer
            .claim_work(
                &ClaimWorkRequest {
                    work_id,
                    expected_run_id: work.active_run_id,
                    expected_work_revision: work.revision,
                    holder: SessionId("coder/aw".into()),
                    ttl_seconds: 3600,
                    actor: actor("coder/aw"),
                    idempotency_key: "aw-claim".into(),
                    claimed_at: at(10),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let started_tree = peer
            .export_task_tree_with_options(&project, &peer_profile.options())
            .unwrap()
            .tree;
        apply_tree(
            &mut recv,
            &project,
            &started_tree,
            false,
            Some("box-recv-aw"),
            "aw-init",
            11,
        )
        .unwrap();

        // Sync `title_revisions` intervening title-only updates (each repeating Started rev 1).
        for i in 0..title_revisions {
            let latest = peer.get_work_item(work_id).unwrap();
            peer.revise_work(
                &ReviseWorkRequest {
                    work_id,
                    expected_revision: latest.revision,
                    authority: WorkPlanningAuthority::Claim {
                        run_id: p_claim.run_id,
                        claim_id: p_claim.claim_id,
                        claim_fence: p_claim.fence,
                        holder: p_claim.holder.clone(),
                    },
                    patch: WorkRevisionPatch {
                        title: Some(format!("Activity witness title {i}")),
                        ..WorkRevisionPatch::default()
                    },
                    actor: actor("coder/aw"),
                    idempotency_key: format!("aw-title-{i}"),
                    updated_at: at(20 + i as i64),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
            let rev_tree = peer
                .export_task_tree_with_options(&project, &peer_profile.options())
                .unwrap()
                .tree;
            apply_tree(
                &mut recv,
                &project,
                &rev_tree,
                false,
                Some("box-recv-aw"),
                &format!("aw-rev-{i}"),
                21 + i as i64,
            )
            .unwrap();
        }

        // Now peer releases the episode (Released, rev 2) AND appends a late decision
        // in the same update.
        let latest = peer.get_work_item(work_id).unwrap();
        peer.release_work(
            &ReleaseWorkRequest {
                work_id,
                run_id: p_claim.run_id,
                expected_work_revision: latest.revision,
                holder: p_claim.holder.clone(),
                claim_id: p_claim.claim_id,
                claim_fence: p_claim.fence,
                reason: "done with slice".into(),
                waiver_reason: Some("handoff".into()),
                actor: actor("coder/aw"),
                idempotency_key: "aw-release".into(),
                released_at: at(200),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
        let latest = peer.get_work_item(work_id).unwrap();
        let dec = peer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/aw".into()),
                    body: "Late decision alongside released peer episode".into(),
                    actor: actor("arch/aw"),
                    idempotency_key: "aw-late-dec".into(),
                    recorded_at: at(201),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let final_tree = peer
            .export_task_tree_with_options(&project, &peer_profile.options())
            .unwrap()
            .tree;

        crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        apply_tree(
            &mut recv,
            &project,
            &final_tree,
            false,
            Some("box-recv-aw"),
            "aw-final",
            202,
        )
        .unwrap();
        let cost = crate::storage::work::cost::finish();
        let doc_decodes = crate::storage::work::task_sync::shared::IDENTITY_WITNESS_DECODES
            .with(std::cell::Cell::get);
        let witness_steps = cost["total"]["sql"]
            .get("activity_witness_lookup")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            witness_steps > 0,
            "expected activity_witness_lookup SQL: {cost}"
        );
        assert!(
            recv.lookup_planning_decision(&project, work_id, &dec.evidence)
                .unwrap()
                .is_some()
        );
        let witness_rows: i64 = recv
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_task_sync_activity_witnesses WHERE machine = ?1",
                ["box-peer-aw"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            witness_rows, 2,
            "work_task_sync_activity_witnesses must deduplicate repeated Started notices to 2 total rows (Started + Released)"
        );

        drop(recv);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        (doc_decodes, witness_steps)
    };
    let (aw_d_small, aw_s_small) = measure_released_witness(2);
    let (aw_d_large, aw_s_large) = measure_released_witness(20);
    assert_eq!(aw_d_small, 0);
    assert_eq!(aw_d_large, 0);
    assert_eq!(
        aw_s_small, aw_s_large,
        "activity_witness_lookup VM steps must stay identical across 2 vs 20 intervening title-only revisions: {aw_s_small} vs {aw_s_large}"
    );
}

#[test]
fn native_replay_shareable_count_ignores_excluded_handoff_successors() {
    use crate::domain::{
        AcceptWorkHandoffRequest, ClaimWorkRequest, OfferWorkHandoffRequest,
        RecordWorkPlanningDecisionRequest, ReleaseWorkRequest,
    };

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("shareable-count-handoff".into());
    let work = create_open(&mut store, &project, "Handoff shareable count");
    let work_id = work.work_id;

    // 1. Shareable claim episode.
    let c1 = store
        .claim_work(
            &ClaimWorkRequest {
                work_id,
                expected_run_id: work.active_run_id,
                expected_work_revision: work.revision,
                holder: SessionId("coder/shareable".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder/shareable"),
                idempotency_key: "hc-c1".into(),
                claimed_at: at(10),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // 2. Hand off to an excluded path-bearing actor (`/tmp/excluded-worker`).
    let mut excluded_actor = actor("excluded/worker");
    excluded_actor.actor_id = "/tmp/excluded-worker".into();
    let item1 = store.get_work_item(work_id).unwrap();
    let offer = store
        .offer_work_handoff(
            &OfferWorkHandoffRequest {
                work_id,
                run_id: c1.run_id,
                expected_work_revision: item1.revision,
                from: c1.holder.clone(),
                to: SessionId("excluded/worker".into()),
                claim_id: c1.claim_id,
                claim_fence: c1.fence,
                ttl_seconds: 3600,
                checkpoint_summary: "handoff to excluded actor".into(),
                actor: actor("coder/shareable"),
                idempotency_key: "hc-offer".into(),
                offered_at: at(11),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let c2 = store
        .accept_work_handoff(
            &AcceptWorkHandoffRequest {
                work_id,
                offer_id: offer.offer_id,
                to: SessionId("excluded/worker".into()),
                actor: excluded_actor.clone(),
                idempotency_key: "hc-accept".into(),
                accepted_at: at(12),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item3 = store.get_work_item(work_id).unwrap();
    store
        .release_work(
            &ReleaseWorkRequest {
                work_id,
                run_id: c2.run_id,
                expected_work_revision: item3.revision,
                claim_id: c2.claim_id,
                claim_fence: c2.fence,
                holder: c2.holder.clone(),
                reason: "done".into(),
                waiver_reason: Some("released".into()),
                actor: excluded_actor,
                idempotency_key: "hc-rel".into(),
                released_at: at(13),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Replay with NativeReplay: entries has 2 raw episodes (shareable + excluded handoff),
    // but shareable_entry_count() MUST count only the 1 shareable episode!
    let final_item = store.get_work_item(work_id).unwrap();
    let events = crate::storage::work::sync_projections::load_activity_events_for_item(
        &store.connection,
        work_id,
    )
    .unwrap();
    let mut replay =
        crate::storage::work::task_sync::activity::NativeReplay::new(&final_item, "host-h", false);
    for (id, ev) in &events {
        replay.step(id, ev).unwrap();
    }
    assert_eq!(
        replay.shareable_entry_count(),
        1,
        "excluded handoff successor must not count toward shareable streaming cap"
    );
    assert_eq!(replay.into_entries().len(), 2);

    // Authoring a portable planning decision still succeeds cleanly.
    store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: final_item.revision,
                session_id: SessionId("arch/hc".into()),
                body: "Decision after shareable->excluded handoff".into(),
                actor: actor("arch/hc"),
                idempotency_key: "hc-dec".into(),
                recorded_at: at(14),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
}

#[test]
fn activity_witness_keyed_probes_stay_constant_across_closed_revisions_and_enforce_conflicts() {
    use crate::task_sync::activity::{ActivityNotice, ActivityState};
    use crate::task_sync::notes::SharedDecision;

    let measure_closed_revisions = |closed_revs: usize| -> (u64, u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("closed-revs.db");
        let mut peer = SqliteStore::open_in_memory().unwrap();
        let mut recv = SqliteStore::open(&db).unwrap();
        let project = ProjectId("decision-closed-rev-probes".into());
        let work = create_open(&mut peer, &project, "Closed rev witness task");
        let other = create_open(&mut peer, &project, "Cross task witness target");
        let work_id = work.work_id;
        let act_id = ObjectId::from_stored("a".repeat(64)).unwrap();
        let shared_actor = crate::task_sync::SharedActor {
            actor_id: "coder/cr".into(),
            actor_kind: "agent".into(),
        };

        let mut base_tree = peer.export_task_tree(&project).unwrap();
        let idx = base_tree
            .tasks
            .iter()
            .position(|t| t.id == work_id)
            .unwrap();
        for rev in 1..=closed_revs {
            let ev_id = if rev == 1 {
                act_id.clone()
            } else {
                ObjectId::from_stored(format!("{rev:064x}")).unwrap()
            };
            let notice = ActivityNotice {
                activity_id: act_id.clone(),
                task_id: work_id,
                state: if rev == 1 {
                    ActivityState::Started
                } else {
                    ActivityState::Released
                },
                state_revision: rev as u64,
                event_id: ev_id,
                actor: shared_actor.clone(),
                origin_machine: "box-cr".into(),
            };
            base_tree.tasks[idx]
                .activity
                .entry("box-cr".into())
                .or_default()
                .insert(act_id.clone(), notice);
            apply_tree(
                &mut recv,
                &project,
                &base_tree,
                false,
                Some("box-recv-cr"),
                &format!("cr-init-{rev}"),
                10 + rev as i64,
            )
            .unwrap();
        }

        // Next revision (`closed_revs + 1`) + late decision must be O(1) across all 3 probes.
        let next_rev = (closed_revs + 1) as u64;
        let next_ev = ObjectId::from_stored(format!("{next_rev:064x}")).unwrap();
        base_tree.tasks[idx]
            .activity
            .entry("box-cr".into())
            .or_default()
            .insert(
                act_id.clone(),
                ActivityNotice {
                    activity_id: act_id.clone(),
                    task_id: work_id,
                    state: ActivityState::Released,
                    state_revision: next_rev,
                    event_id: next_ev,
                    actor: shared_actor.clone(),
                    origin_machine: "box-cr".into(),
                },
            );
        let late_dec_id = ObjectId::from_stored("d".repeat(64)).unwrap();
        base_tree.tasks[idx].decisions.push(SharedDecision {
            id: late_dec_id.clone(),
            body: "Late decision alongside high closed state_revision".into(),
            author: crate::task_sync::SharedActor {
                actor_id: "arch/cr".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(101),
        });

        crate::storage::work::cost::start();
        apply_tree(
            &mut recv,
            &project,
            &base_tree,
            false,
            Some("box-recv-cr"),
            "cr-late",
            102,
        )
        .unwrap();
        let cost = crate::storage::work::cost::finish();
        let owner_steps = cost["total"]["sql"]
            .get("activity_witness_lookup")
            .and_then(|e| e["vm_steps"].as_u64())
            .unwrap_or(0);
        let rev_steps = cost["total"]["sql"]
            .get("activity_witness_rev_lookup")
            .and_then(|e| e["vm_steps"].as_u64())
            .unwrap_or(0);
        let event_steps = cost["total"]["sql"]
            .get("activity_witness_event_lookup")
            .and_then(|e| e["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            owner_steps > 0 && rev_steps > 0 && event_steps > 0,
            "{cost}"
        );

        // Conflict checks still hold with O(1) keyed probes:
        // (a) Equal state_revision with a different notice -> DivergentPlanning.
        let mut same_rev_diff = base_tree.tasks[idx].clone();
        same_rev_diff.activity.get_mut("box-cr").unwrap().insert(
            act_id.clone(),
            ActivityNotice {
                activity_id: act_id.clone(),
                task_id: work_id,
                state: ActivityState::Released,
                state_revision: 2,
                event_id: ObjectId::from_stored("e".repeat(64)).unwrap(),
                actor: shared_actor.clone(),
                origin_machine: "box-cr".into(),
            },
        );
        assert!(matches!(
            crate::storage::work::task_sync::shared::validate_identities(
                &recv.connection,
                &same_rev_diff,
                &project,
            ),
            Err(StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
                ..
            })
        ));

        // (b) Reused historical event_id with a higher state_revision -> DivergentPlanning.
        let mut dup_event = base_tree.tasks[idx].clone();
        dup_event.activity.get_mut("box-cr").unwrap().insert(
            act_id.clone(),
            ActivityNotice {
                activity_id: act_id.clone(),
                task_id: work_id,
                state: ActivityState::Released,
                state_revision: next_rev + 1,
                event_id: ObjectId::from_stored(format!("{:064x}", 2u64)).unwrap(),
                actor: shared_actor.clone(),
                origin_machine: "box-cr".into(),
            },
        );
        assert!(matches!(
            crate::storage::work::task_sync::shared::validate_identities(
                &recv.connection,
                &dup_event,
                &project,
            ),
            Err(StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
                ..
            })
        ));

        // (c) Changed actor attribution -> DivergentPlanning.
        let mut bad_actor = base_tree.tasks[idx].clone();
        bad_actor.activity.get_mut("box-cr").unwrap().insert(
            act_id.clone(),
            ActivityNotice {
                activity_id: act_id.clone(),
                task_id: work_id,
                state: ActivityState::Released,
                state_revision: next_rev + 1,
                event_id: ObjectId::from_stored("f".repeat(64)).unwrap(),
                actor: crate::task_sync::SharedActor {
                    actor_id: "coder/different".into(),
                    actor_kind: "agent".into(),
                },
                origin_machine: "box-cr".into(),
            },
        );
        assert!(matches!(
            crate::storage::work::task_sync::shared::validate_identities(
                &recv.connection,
                &bad_actor,
                &project,
            ),
            Err(StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
                ..
            })
        ));

        // (d) Cross-task activity identity reuse -> IdCollision.
        let other_idx = base_tree
            .tasks
            .iter()
            .position(|t| t.id == other.work_id)
            .unwrap();
        let mut cross_task = base_tree.tasks[other_idx].clone();
        cross_task
            .activity
            .entry("box-cr".into())
            .or_default()
            .insert(
                act_id.clone(),
                ActivityNotice {
                    activity_id: act_id.clone(),
                    task_id: other.work_id,
                    state: ActivityState::Started,
                    state_revision: 1,
                    event_id: act_id.clone(),
                    actor: shared_actor,
                    origin_machine: "box-cr".into(),
                },
            );
        let cross_err = crate::storage::work::task_sync::shared::validate_identities(
            &recv.connection,
            &cross_task,
            &project,
        )
        .unwrap_err();
        assert!(matches!(
            cross_err,
            StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::IdCollision,
                ..
            }
        ));
        assert!(
            cross_err.to_string().contains("retained for project"),
            "{cross_err}"
        );

        drop(recv);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        (owner_steps, rev_steps, event_steps)
    };

    let (o2, r2, e2) = measure_closed_revisions(2);
    let (o20, r20, e20) = measure_closed_revisions(20);
    assert_eq!(
        o2, o20,
        "owner probe steps must stay constant: {o2} vs {o20}"
    );
    assert_eq!(r2, r20, "rev probe steps must stay constant: {r2} vs {r20}");
    assert_eq!(
        e2, e20,
        "event probe steps must stay constant: {e2} vs {e20}"
    );
}

#[test]
fn origin_only_decision_lookup_uses_keyed_origin_decisions_projection_without_sibling_scan() {
    use crate::domain::RecordWorkPlanningDecisionRequest;

    let measure_origin_lookup = |sibling_count: usize| -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("origin-dec-lookup.db");
        let mut peer = SqliteStore::open_in_memory().unwrap();
        let mut recv = SqliteStore::open(&db).unwrap();
        let project = ProjectId("origin-decisions-keyed-lookup".into());
        let work = create_open(&mut peer, &project, "Origin decision lookup task");
        let work_id = work.work_id;

        let big_body = "B".repeat(16 * 1024);
        for i in 0..sibling_count {
            let latest = peer.get_work_item(work_id).unwrap();
            peer.record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/od".into()),
                    body: format!("SIBLING_{i}:{big_body}"),
                    actor: actor("arch/od"),
                    idempotency_key: format!("od-sib-{i}"),
                    recorded_at: at(10 + i as i64),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        }
        let latest = peer.get_work_item(work_id).unwrap();
        let target = peer
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/od".into()),
                    body: "Short target origin decision".into(),
                    actor: actor("arch/od"),
                    idempotency_key: "od-target".into(),
                    recorded_at: at(100),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let tree = peer.export_task_tree(&project).unwrap();
        recv.import_task_tree(&project, &actor("importer"), &tree, false, at(101))
            .unwrap();

        // Lookup exercises the keyed `work_task_sync_origin_decisions` path directly.
        crate::storage::work::cost::start();
        let found = recv
            .lookup_planning_decision(&project, work_id, &target.evidence)
            .unwrap()
            .expect("origin-only decision must be found");
        let cost = crate::storage::work::cost::finish();
        assert_eq!(found.0.body, "Short target origin decision");
        assert_eq!(found.0.id, target.evidence);
        let origin_steps = cost["total"]["sql"]
            .get("lookup_shared_decision_origin_probe")
            .and_then(|e| e["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            origin_steps > 0,
            "expected lookup_shared_decision_origin_probe SQL: {cost}"
        );

        drop(recv);
        assert!(
            SqliteStore::repair_rebuildable_projections(&db)
                .unwrap()
                .is_healthy()
        );
        let reopened = SqliteStore::open(&db).unwrap();
        assert!(reopened.verify_all().unwrap().is_healthy());
        let after_repair = reopened
            .lookup_planning_decision(&project, work_id, &target.evidence)
            .unwrap()
            .expect("decision must remain retrievable after projection repair");
        assert_eq!(after_repair.0.body, "Short target origin decision");
        origin_steps
    };

    let s2 = measure_origin_lookup(2);
    let s20 = measure_origin_lookup(20);
    assert_eq!(
        s2, s20,
        "origin-only decision lookup VM steps must stay identical across 2 vs 20 large sibling decisions: {s2} vs {s20}"
    );
}

#[test]
fn open_capture_skips_lifecycle_history_and_completed_note_budget_reads_single_latest_event() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkNoteRequest, RecordWorkPlanningDecisionRequest,
        ReopenWorkRequest,
    };

    let run_cycles = |cycles: usize, leave_completed: bool| -> (usize, u64) {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("lifecycle-skip-and-budget".into());
        let work = create_open(&mut store, &project, "Repeated complete reopen task");
        let work_id = work.work_id;
        let mut tick = 10i64;
        for c in 0..cycles {
            let item = store.get_work_item(work_id).unwrap();
            let held = store
                .claim_work(
                    &ClaimWorkRequest {
                        work_id,
                        expected_run_id: item.active_run_id,
                        expected_work_revision: item.revision,
                        holder: SessionId(format!("worker/lc-{c}")),
                        ttl_seconds: 3600,
                        recovery_reason: None,
                        actor: actor(&format!("worker/lc-{c}")),
                        idempotency_key: format!("lc-claim-{c}"),
                        claimed_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
            let ev = crate::storage::work::test_support::evidence(
                &mut store,
                &item,
                &held,
                &format!("worker/lc-{c}"),
                &format!("lc-ev-{c}"),
                tick,
            );
            tick += 1;
            crate::storage::work::test_support::checkpoint(
                &mut store,
                &item,
                &held,
                &format!("worker/lc-{c}"),
                &format!("lc-ck-{c}"),
                tick,
                std::slice::from_ref(&ev),
            );
            crate::storage::work::test_support::complete(
                &mut store,
                &item,
                &held,
                &format!("worker/lc-{c}"),
                &ev,
                &format!("lc-done-{c}"),
                tick,
            )
            .unwrap();
            tick += 1;
            if !leave_completed || c + 1 < cycles {
                let done_item = store.get_work_item(work_id).unwrap();
                store
                    .reopen_work(
                        &ReopenWorkRequest {
                            work_id,
                            expected_work_revision: done_item.revision,
                            reason: format!("reopen cycle {c}"),
                            actor: actor("planner/lc"),
                            idempotency_key: format!("lc-reopen-{c}"),
                            reopened_at: at(tick),
                        },
                        &crate::DevelopmentNoopRedactor,
                    )
                    .unwrap();
                tick += 1;
            }
        }

        if !leave_completed {
            let open_item = store.get_work_item(work_id).unwrap();
            store
                .record_work_planning_decision(
                    &RecordWorkPlanningDecisionRequest {
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: open_item.revision,
                        session_id: SessionId("arch/lc".into()),
                        body: "Decision on reopened open task".into(),
                        actor: actor("arch/lc"),
                        idempotency_key: "lc-dec".into(),
                        recorded_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            crate::storage::work::query::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
            let exported = store.export_task_tree(&project).unwrap();
            assert_eq!(exported.tasks.len(), 1);
            assert!(exported.tasks[0].completion.is_none());
            let reads = crate::storage::work::query::COMPLETION_LIFECYCLE_ROW_READS
                .with(std::cell::Cell::get);
            (reads, 0)
        } else {
            // Seed a notes-on profile head and a decision (recorded before the final complete).
            // Reopen once to record a decision, then complete once more so the task is Completed
            // with decisions under a notes-on profile.
            let done_item = store.get_work_item(work_id).unwrap();
            store
                .reopen_work(
                    &ReopenWorkRequest {
                        work_id,
                        expected_work_revision: done_item.revision,
                        reason: "record decision before final complete".into(),
                        actor: actor("planner/lc"),
                        idempotency_key: "lc-reopen-dec".into(),
                        reopened_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
            let open_item = store.get_work_item(work_id).unwrap();
            store
                .record_work_planning_decision(
                    &RecordWorkPlanningDecisionRequest {
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: open_item.revision,
                        session_id: SessionId("arch/lc".into()),
                        body: "Decision on task that later completes".into(),
                        actor: actor("arch/lc"),
                        idempotency_key: "lc-dec-done".into(),
                        recorded_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
            let held = store
                .claim_work(
                    &ClaimWorkRequest {
                        work_id,
                        expected_run_id: open_item.active_run_id,
                        expected_work_revision: open_item.revision,
                        holder: SessionId("worker/lc-final".into()),
                        ttl_seconds: 3600,
                        recovery_reason: None,
                        actor: actor("worker/lc-final"),
                        idempotency_key: "lc-claim-final".into(),
                        claimed_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
            let ev = crate::storage::work::test_support::evidence(
                &mut store,
                &open_item,
                &held,
                "worker/lc-final",
                "lc-ev-final",
                tick,
            );
            tick += 1;
            crate::storage::work::test_support::checkpoint(
                &mut store,
                &open_item,
                &held,
                "worker/lc-final",
                "lc-ck-final",
                tick,
                std::slice::from_ref(&ev),
            );
            crate::storage::work::test_support::complete(
                &mut store,
                &open_item,
                &held,
                "worker/lc-final",
                &ev,
                "lc-done-final",
                tick,
            )
            .unwrap();
            tick += 1;
            let notes_profile = ExportProfile {
                include_notes: true,
                origin_machine: Some("box-lc".into()),
            };
            let folder_head = crate::storage::work::task_sync::folder_head::FolderHead {
                project_id: project.clone(),
                profile: notes_profile,
                previous: None,
                reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
                cut: crate::task_sync::progress::ExportCut {
                    position: 1,
                    anchor: None,
                },
                decision_position: None,
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
                source: None,
                disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                    commit: "a".repeat(40),
                },
                pending: std::collections::BTreeMap::new(),
                unexported: std::collections::BTreeSet::new(),
                exported: std::collections::BTreeMap::new(),
                rewritten: false,
            };
            let tx = store.begin_work_mutation().unwrap();
            crate::storage::work::task_sync::folder_head::append_on(&tx, &folder_head).unwrap();
            tx.commit().unwrap();

            let mut late_actor = actor("worker/lc-final");
            late_actor
                .provenance_chain
                .push(crate::domain::ProvenanceLink {
                    relation: crate::domain::ProvenanceRelation::DerivedFrom,
                    source: crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
                    reference: Some(
                        crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into(),
                    ),
                });
            let completed_item = store.get_work_item(work_id).unwrap();
            crate::storage::work::query::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
            crate::storage::work::cost::start();
            store
                .record_work_note(
                    &RecordWorkNoteRequest {
                        status: false,
                        work_id,
                        run_id: held.run_id,
                        expected_work_revision: completed_item.revision,
                        holder: held.holder.clone(),
                        claim_id: held.claim_id,
                        claim_fence: held.fence,
                        summary: "Late note on completed decision-bearing task".into(),
                        refs: Vec::new(),
                        actor: late_actor,
                        idempotency_key: "lc-late-note".into(),
                        recorded_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let cost = crate::storage::work::cost::finish();
            let reads = crate::storage::work::query::COMPLETION_LIFECYCLE_ROW_READS
                .with(std::cell::Cell::get);
            let steps = cost["total"]["sql"]
                .get("latest_completion_lifecycle_event")
                .and_then(|e| e["vm_steps"].as_u64())
                .unwrap_or(0);
            (reads, steps)
        }
    };

    let (open_reads_1, _) = run_cycles(1, false);
    let (open_reads_10, _) = run_cycles(10, false);
    assert_eq!(open_reads_1, 0, "open capture must skip lifecycle history");
    assert_eq!(open_reads_10, 0, "open capture must skip lifecycle history");

    let (comp_reads_1, comp_steps_1) = run_cycles(1, true);
    let (comp_reads_10, comp_steps_10) = run_cycles(10, true);
    assert_eq!(
        comp_reads_1, 1,
        "completed late-note budget must read 1 latest event"
    );
    assert_eq!(
        comp_reads_10, 1,
        "completed late-note budget must read 1 latest event"
    );
    assert!(comp_steps_1 > 0);
    assert_eq!(
        comp_steps_1, comp_steps_10,
        "latest_completion_lifecycle_event VM steps must stay constant across 1 vs 10 cycles: {comp_steps_1} vs {comp_steps_10}"
    );
}

#[test]
fn activity_witness_key_preserves_full_u64_state_revision_above_i64_max() {
    use crate::task_sync::activity::{ActivityNotice, ActivityState};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("u64-rev.db");
    let mut peer = SqliteStore::open_in_memory().unwrap();
    let mut recv = SqliteStore::open(&db).unwrap();
    let project = ProjectId("u64-activity-rev".into());
    let work = create_open(&mut peer, &project, "High u64 state revision task");
    let work_id = work.work_id;
    let act_id = ObjectId::from_stored("b".repeat(64)).unwrap();
    let shared_actor = crate::task_sync::SharedActor {
        actor_id: "coder/u64".into(),
        actor_kind: "agent".into(),
    };
    let high_rev: u64 = 9_223_372_036_854_776_000;
    assert!(i64::try_from(high_rev).is_err());

    let mut tree = peer.export_task_tree(&project).unwrap();
    tree.tasks[0]
        .activity
        .entry("box-u64".into())
        .or_default()
        .insert(
            act_id.clone(),
            ActivityNotice {
                activity_id: act_id.clone(),
                task_id: work_id,
                state: ActivityState::Released,
                state_revision: high_rev,
                event_id: ObjectId::from_stored("9".repeat(64)).unwrap(),
                actor: shared_actor.clone(),
                origin_machine: "box-u64".into(),
            },
        );
    apply_tree(
        &mut recv,
        &project,
        &tree,
        false,
        Some("box-recv-u64"),
        "u64-init",
        10,
    )
    .expect("closed activity notice with u64 state_revision > i64::MAX must import cleanly");

    // Equal high revision with a different notice must still be refused.
    let mut conflicting = tree.tasks[0].clone();
    conflicting.activity.get_mut("box-u64").unwrap().insert(
        act_id.clone(),
        ActivityNotice {
            activity_id: act_id,
            task_id: work_id,
            state: ActivityState::Finished,
            state_revision: high_rev,
            event_id: ObjectId::from_stored("8".repeat(64)).unwrap(),
            actor: shared_actor,
            origin_machine: "box-u64".into(),
        },
    );
    assert!(matches!(
        crate::storage::work::task_sync::shared::validate_identities(
            &recv.connection,
            &conflicting,
            &project,
        ),
        Err(StoreError::TaskSyncRefused {
            refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
            ..
        })
    ));

    // Projection repair and doctor verification must preserve high u64 revisions cleanly.
    drop(recv);
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn tied_notes_off_and_notes_on_folder_heads_budget_across_both_profiles() {
    use crate::domain::{
        ClaimWorkRequest, RecordWorkNoteRequest, RecordWorkPlanningDecisionRequest,
    };

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("tied-profile-budget".into());
    let work = create_open(&mut store, &project, "Tied profile rebuild task");
    let work_id = work.work_id;

    // Add large shareable notes (~960 KiB total) while task is open.
    let claim = store
        .claim_work(
            &ClaimWorkRequest {
                work_id,
                expected_run_id: work.active_run_id,
                expected_work_revision: work.revision,
                holder: SessionId("coder/tie".into()),
                ttl_seconds: 3600,
                recovery_reason: None,
                actor: actor("coder/tie"),
                idempotency_key: "tie-claim".into(),
                claimed_at: at(10),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let note_body = "N".repeat(60 * 1024);
    for i in 0..16 {
        let item = store.get_work_item(work_id).unwrap();
        store
            .record_work_note(
                &RecordWorkNoteRequest {
                    status: false,
                    work_id,
                    run_id: claim.run_id,
                    expected_work_revision: item.revision,
                    holder: claim.holder.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    summary: format!("NOTE_{i}:{note_body}"),
                    refs: Vec::new(),
                    actor: actor("coder/tie"),
                    idempotency_key: format!("tie-note-{i}"),
                    recorded_at: at(11 + i),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
    }

    // Record BOTH a notes-off head and a notes-on head at the EXACT SAME
    // `(cut_position, decision_position)` (as after an explicit profile rebuild
    // with no intervening local work).
    let cut = crate::task_sync::progress::ExportCut {
        position: 50,
        anchor: None,
    };
    let tx = store.begin_work_mutation().unwrap();
    for (include_notes, commit_char) in [(false, "a"), (true, "b")] {
        let head = crate::storage::work::task_sync::folder_head::FolderHead {
            project_id: project.clone(),
            profile: ExportProfile {
                include_notes,
                origin_machine: Some("box-tie".into()),
            },
            previous: None,
            reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Rebuild,
            cut: cut.clone(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: None,
            disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
                commit: commit_char.repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: true,
        };
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    }
    tx.commit().unwrap();

    // A 60 KiB decision fits easily under notes-off alone, but exceeds 1 MiB
    // once the 16 x 60 KiB notes are included under the tied notes-on head.
    let item = store.get_work_item(work_id).unwrap();
    let err = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: item.revision,
                session_id: SessionId("arch/tie".into()),
                body: "D".repeat(60 * 1024),
                actor: actor("arch/tie"),
                idempotency_key: "tie-dec-over".into(),
                recorded_at: at(50),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("tied notes-off/notes-on heads must budget against the notes-on profile too");
    assert!(
        err.to_string().contains("1048576"),
        "expected 1 MiB budget refusal: {err}"
    );
}

#[test]
fn completed_decision_bearing_task_export_uses_keyed_latest_completion_without_replaying_cycles() {
    use crate::storage::work::query;
    use crate::storage::work::test_support::{checkpoint, claim, complete, evidence};

    let project = ProjectId("completed-decision-cycles".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let created = store
        .create_work(
            &root_request(&project.0, "Decision task with reopen cycles", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let work_id = created.work_id;
    let dec_id = record_decision(
        &mut store,
        &project,
        work_id,
        "Preserve keyed latest-completion export across reopen cycles",
        "architect/a",
        "dec-cycles-1",
        2,
    );

    let mut tick = 3i64;
    for cycle in 0..4usize {
        let item = store.get_work_item(work_id).unwrap();
        let held = claim(
            &mut store,
            &item,
            &format!("worker-{cycle}"),
            &format!("claim-{cycle}"),
            tick,
            3600,
        );
        let ev = evidence(
            &mut store,
            &item,
            &held,
            &format!("worker-{cycle}"),
            &format!("ev-{cycle}"),
            tick,
        );
        tick += 1;
        checkpoint(
            &mut store,
            &item,
            &held,
            &format!("worker-{cycle}"),
            &format!("ck-{cycle}"),
            tick,
            std::slice::from_ref(&ev),
        );
        complete(
            &mut store,
            &item,
            &held,
            &format!("worker-{cycle}"),
            &ev,
            &format!("done-{cycle}"),
            tick,
        )
        .unwrap();
        tick += 1;
        if cycle + 1 < 4 {
            let done_item = store.get_work_item(work_id).unwrap();
            store
                .reopen_work(
                    &crate::domain::ReopenWorkRequest {
                        work_id,
                        expected_work_revision: done_item.revision,
                        reason: format!("reopen cycle {cycle}"),
                        actor: actor("architect/a"),
                        idempotency_key: format!("reopen-{cycle}"),
                        reopened_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
        }
    }

    let profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    query::LIFECYCLE_RETIRED_CHECK_STEPS.with(|c| c.set(0));
    query::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
    let capture = store
        .capture_task_documents(&project, &profile, [work_id])
        .unwrap();
    assert_eq!(
        query::LIFECYCLE_RETIRED_CHECK_STEPS.with(std::cell::Cell::get),
        0,
        "ordinary capture must not replay prior complete/reopen cycles"
    );
    assert_eq!(
        query::COMPLETION_LIFECYCLE_ROW_READS.with(std::cell::Cell::get),
        1,
        "ordinary capture must read only the single latest completion lifecycle event"
    );
    let crate::task_sync::CapturedTask::Present(doc) = capture.documents.get(&work_id).unwrap()
    else {
        panic!("expected captured completed decision task");
    };
    assert_eq!(doc.decisions.len(), 1);
    assert_eq!(doc.decisions[0].id, dec_id);
    assert!(doc.completion.is_some());
}

#[test]
fn notes_enabled_decision_export_skips_historical_completion_cycles_for_non_completion_notes() {
    use crate::domain::RecordWorkObservationRequest;
    use crate::storage::work::query;
    use crate::storage::work::test_support::{checkpoint, claim, complete, evidence};

    let dir = tempfile::tempdir().unwrap();
    for cycles in [1usize, 6usize] {
        let db = dir.path().join(format!("notes-on-cycles-{cycles}.db"));
        let project = ProjectId(format!("notes-on-cycles-{cycles}"));
        let work_id;
        let note_id;
        let dec_id;
        {
            let mut store = SqliteStore::open(&db).unwrap();
            let created = store
                .create_work(
                    &root_request(&project.0, "Notes-enabled task with reopen cycles", 0),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            work_id = created.work_id;

            // One ordinary shareable note outside any completion checkpoint.
            let note_receipt = store
                .record_work_observation(
                    &RecordWorkObservationRequest {
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: created.revision,
                        session_id: SessionId("coder/a".into()),
                        status: false,
                        summary: "Ordinary shareable note outside completion checkpoints".into(),
                        refs: Vec::new(),
                        actor: crate::domain::non_holder_note_actor(actor("coder/a")),
                        idempotency_key: format!("ord-note-{cycles}"),
                        recorded_at: at(2),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            note_id = note_receipt.evidence;

            let mut tick = 3i64;
            for cycle in 0..cycles {
                let item = store.get_work_item(work_id).unwrap();
                let held = claim(
                    &mut store,
                    &item,
                    &format!("worker-{cycle}"),
                    &format!("claim-{cycles}-{cycle}"),
                    tick,
                    3600,
                );
                // `test_support::evidence` sets `refs`, keeping completion evidence
                // non-shareable so the shareable candidate set stays fixed to the
                // single ordinary note above.
                let ev = evidence(
                    &mut store,
                    &item,
                    &held,
                    &format!("worker-{cycle}"),
                    &format!("ev-{cycles}-{cycle}"),
                    tick,
                );
                tick += 1;
                checkpoint(
                    &mut store,
                    &item,
                    &held,
                    &format!("worker-{cycle}"),
                    &format!("ck-{cycles}-{cycle}"),
                    tick,
                    std::slice::from_ref(&ev),
                );
                complete(
                    &mut store,
                    &item,
                    &held,
                    &format!("worker-{cycle}"),
                    &ev,
                    &format!("done-{cycles}-{cycle}"),
                    tick,
                )
                .unwrap();
                tick += 1;
                let done_item = store.get_work_item(work_id).unwrap();
                store
                    .reopen_work(
                        &crate::domain::ReopenWorkRequest {
                            work_id,
                            expected_work_revision: done_item.revision,
                            reason: format!("reopen cycle {cycle}"),
                            actor: actor("architect/a"),
                            idempotency_key: format!("reopen-{cycles}-{cycle}"),
                            reopened_at: at(tick),
                        },
                        &crate::DevelopmentNoopRedactor,
                    )
                    .unwrap();
                tick += 1;
            }

            // Record a portable planning decision after the reopen cycles.
            dec_id = record_decision(
                &mut store,
                &project,
                work_id,
                "Decision captured with notes enabled without replaying completion cycles",
                "architect/a",
                &format!("dec-notes-on-{cycles}"),
                tick,
            );

            let profile = ExportProfile {
                include_notes: true,
                origin_machine: Some("box-a".into()),
            };
            query::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
            let capture = store
                .capture_task_documents(&project, &profile, [work_id])
                .unwrap();
            assert_eq!(
                query::COMPLETION_LIFECYCLE_ROW_READS.with(std::cell::Cell::get),
                0,
                "notes-enabled capture for non-completion candidates must not replay completion cycles (cycles={cycles})"
            );
            let crate::task_sync::CapturedTask::Present(doc) =
                capture.documents.get(&work_id).unwrap()
            else {
                panic!("expected captured document");
            };
            assert_eq!(doc.notes.len(), 1);
            assert_eq!(doc.notes[0].id, note_id);
            assert_eq!(doc.decisions.len(), 1);
            assert_eq!(doc.decisions[0].id, dec_id);

            // Also verify the omission-free SyncRef capture path (`notes::capture_without_omissions`)
            // skips historical completion cycles identically.
            query::COMPLETION_LIFECYCLE_ROW_READS.with(|c| c.set(0));
            let no_omissions = store
                .work_read_snapshot(|snapshot| {
                    crate::storage::work::task_sync::with_origin_scope(&snapshot.connection, || {
                        crate::storage::work::task_sync::capture::capture_on_without_omissions(
                            &snapshot.connection,
                            &project,
                            &profile,
                            std::collections::BTreeSet::from([work_id]),
                        )
                    })
                })
                .unwrap();
            assert_eq!(
                query::COMPLETION_LIFECYCLE_ROW_READS.with(std::cell::Cell::get),
                0,
                "omission-free capture for non-completion candidates must not replay completion cycles (cycles={cycles})"
            );
            assert_eq!(no_omissions.documents, capture.documents);

            // Verify doctor detects drift and repair_rebuildable_projections restores
            // `work_completion_supersession_members`.
            if cycles == 6 {
                let member_count: i64 = store
                    .connection
                    .query_row(
                        "SELECT COUNT(*) FROM work_completion_supersession_members WHERE project_id = ?1 AND work_id = ?2",
                        rusqlite::params![project.0, work_id.0.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    member_count, 12,
                    "6 cycles x (checkpoint + evidence) = 12 supersession member rows"
                );
                store
                    .connection
                    .execute("DELETE FROM work_completion_supersession_members", [])
                    .unwrap();
                let report = store.verify_all().unwrap();
                assert!(!report.is_healthy());
                assert!(
                    report
                        .invalid_work_records
                        .iter()
                        .any(|msg| msg.contains("work_completion_supersession_members:")),
                    "doctor must report work_completion_supersession_members drift: {:?}",
                    report.invalid_work_records
                );
            }
        }
        if cycles == 6 {
            assert!(
                SqliteStore::repair_rebuildable_projections(&db)
                    .unwrap()
                    .is_healthy()
            );
            let reopened = SqliteStore::open(&db).unwrap();
            assert!(reopened.verify_all().unwrap().is_healthy());
        }
    }
}

#[test]
fn detach_work_enforces_decision_bearing_lifecycle_byte_limit() {
    let project = ProjectId("detach-decision-budget".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let parent = store
        .create_work(
            &root_request(&project.0, "Parent to cancel before child detach", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let plan = store
        .decompose_work(
            &crate::domain::DecomposeWorkRequest {
                parent_id: parent.work_id,
                expected_parent_revision: parent.revision,
                children: vec![crate::domain::ChildWorkDraft {
                    external_ref: None,
                    notes: Vec::new(),
                    local_key: "detach-child".into(),
                    child_requirement: crate::domain::ChildRequirement::Optional,
                    title: "Decision-bearing child near 1 MiB".into(),
                    outcome: "Must refuse detach when disposal metadata crosses 1 MiB".into(),
                    acceptance: vec!["Stays within 1 MiB exchange limit".into()],
                    acceptance_bindings: Vec::new(),
                    kind: crate::domain::WorkItemKind::Task,
                    priority: 0,
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                    evaluation_mode: None,
                }],
                prerequisites: Vec::new(),
                authority: crate::domain::WorkPlanningAuthority::Project,
                actor: actor("architect/a"),
                idempotency_key: "decompose-detach-budget".into(),
                created_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let child = plan.children[0].work_id;
    let parent_now = plan.parent;
    let owned = claim(&mut store, &parent_now, "parent", "claim-parent", 2, 100);
    let proof = crate::storage::work::test_support::evidence(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        "parent-ev",
        3,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        "parent-cp",
        4,
        std::slice::from_ref(&proof),
    );
    crate::storage::work::test_support::complete(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        &proof,
        "parent-done",
        5,
    )
    .unwrap();

    // Seed 16 x 60 KiB decisions on the child, then fill to ~128 bytes below 1 MiB.
    store
        .seed_native_decisions_for_budget_test(
            &project,
            child,
            16,
            "DETACH",
            'd',
            60 * 1024,
            &actor("architect/a"),
            at(10),
        )
        .unwrap();
    let exported = store.export_task_tree(&project).unwrap();
    let child_doc = exported
        .tasks
        .iter()
        .find(|doc| doc.id == child)
        .expect("child doc");
    let current_bytes = crate::task_sync::pretty(child_doc).unwrap().len();
    let slack =
        usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap() - current_bytes;
    let pad = slack.saturating_sub(320);
    record_decision(
        &mut store,
        &project,
        child,
        &"P".repeat(pad),
        "architect/a",
        "detach-pad",
        25,
    );

    let child_now = store.get_work_item(child).unwrap();
    let err = store
        .detach_work(
            &crate::domain::DetachWorkRequest {
                project_id: project.clone(),
                work_id: child,
                expected_work_revision: child_now.revision,
                reason: "D".repeat(512),
                actor: actor("architect/a"),
                idempotency_key: "detach-over-limit".into(),
                detached_at: at(30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("detaching a decision-bearing child past 1 MiB must refuse before commit");
    assert!(
        err.to_string().contains("1048576"),
        "expected 1 MiB decision budget refusal on detach: {err}"
    );
    assert_eq!(
        store.get_work_item(child).unwrap().lifecycle,
        crate::WorkLifecycle::Open,
        "refused detach must leave original child open"
    );
    assert_eq!(
        store.export_task_tree(&project).unwrap().tasks.len(),
        2,
        "refused detach must roll back replacement root creation"
    );
}

#[test]
fn counted_capture_skips_excluded_activity_history_while_preserving_omission_counts() {
    use crate::storage::work::task_sync::activity::ACTIVITY_EVENT_VISITS;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("counted-excluded-activity.db");
    let project = ProjectId("counted-excluded-activity".into());
    let work_id;
    let dec_id;
    {
        let mut store = SqliteStore::open(&db).unwrap();
        let created = store
            .create_work(
                &root_request(&project.0, "Excluded activity cycles with decision", 0),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        work_id = created.work_id;

        // Repeatedly claim and release under an excluded actor (path-shaped actor_id).
        let excluded_actor = actor("C:\\private\\actor");
        let mut tick = 2i64;
        for cycle in 0..8usize {
            let item = store.get_work_item(work_id).unwrap();
            let held = store
                .claim_work(
                    &crate::domain::ClaimWorkRequest {
                        work_id,
                        expected_work_revision: item.revision,
                        expected_run_id: item.active_run_id,
                        holder: SessionId("C:\\private\\actor".into()),
                        ttl_seconds: 3600,
                        recovery_reason: None,
                        actor: excluded_actor.clone(),
                        idempotency_key: format!("excl-claim-{cycle}"),
                        claimed_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
            let item_after_claim = store.get_work_item(work_id).unwrap();
            store
                .release_work(
                    &crate::domain::ReleaseWorkRequest {
                        work_id,
                        run_id: held.run_id,
                        expected_work_revision: item_after_claim.revision,
                        holder: held.holder,
                        claim_id: held.claim_id,
                        claim_fence: held.fence,
                        reason: format!("done cycle {cycle}"),
                        waiver_reason: Some("no work started".into()),
                        actor: excluded_actor.clone(),
                        idempotency_key: format!("excl-release-{cycle}"),
                        released_at: at(tick),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            tick += 1;
        }

        dec_id = record_decision(
            &mut store,
            &project,
            work_id,
            "Decision captured with counted omissions without decoding excluded activity",
            "architect/a",
            "dec-counted-excl",
            tick,
        );

        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-a".into()),
        };
        ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
        let capture = store
            .capture_task_documents(&project, &profile, [work_id])
            .unwrap();
        assert_eq!(
            ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get),
            0,
            "counted capture must not decode excluded-author activity history"
        );
        let total_omitted: usize = capture.activity_omissions.counts.values().sum();
        assert_eq!(
            total_omitted, 8,
            "counted capture must still report all 8 omitted excluded-author activity episodes: {:?}",
            capture.activity_omissions.counts
        );
        let crate::task_sync::CapturedTask::Present(doc) = capture.documents.get(&work_id).unwrap()
        else {
            panic!("expected captured document");
        };
        assert_eq!(doc.decisions.len(), 1);
        assert_eq!(doc.decisions[0].id, dec_id);
        assert!(doc.activity.is_empty());

        // Verify doctor detects drift on `work_activity_excluded_counts` and repair restores it.
        store
            .connection
            .execute("DELETE FROM work_activity_excluded_counts", [])
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy());
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_activity_excluded_counts:")),
            "doctor must detect work_activity_excluded_counts drift: {:?}",
            report.invalid_work_records
        );
    }
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn detach_with_expired_claim_accounts_for_abandoned_activity_growth_at_exact_limit() {
    let project = ProjectId("detach-expired-claim-budget".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let parent = store
        .create_work(
            &root_request(&project.0, "Parent completed before child detach", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let plan = store
        .decompose_work(
            &crate::domain::DecomposeWorkRequest {
                parent_id: parent.work_id,
                expected_parent_revision: parent.revision,
                children: vec![crate::domain::ChildWorkDraft {
                    external_ref: None,
                    notes: Vec::new(),
                    local_key: "detach-expired-child".into(),
                    child_requirement: crate::domain::ChildRequirement::Optional,
                    title: "Child with expired claim near exact 1 MiB".into(),
                    outcome: "Must count started->abandoned activity growth on detach".into(),
                    acceptance: vec!["Refuses 2-byte overflow on detach".into()],
                    acceptance_bindings: Vec::new(),
                    kind: crate::domain::WorkItemKind::Task,
                    priority: 0,
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                    evaluation_mode: None,
                }],
                prerequisites: Vec::new(),
                authority: crate::domain::WorkPlanningAuthority::Project,
                actor: actor("architect/a"),
                idempotency_key: "decompose-detach-expired".into(),
                created_at: at(1),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let child = plan.children[0].work_id;
    let child_item = plan.children[0].clone();
    // Give the child a short-lived claim (expires at t=12) while parent is still open
    // so it has a shareable `started` activity notice that `detach_work` will turn into
    // `abandoned` (+2 bytes).
    let child_owned = claim(&mut store, &child_item, "worker/a", "claim-child", 2, 10);
    let child_proof = crate::storage::work::test_support::evidence(
        &mut store,
        &child_item,
        &child_owned,
        "worker/a",
        "ev-child",
        3,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &child_item,
        &child_owned,
        "worker/a",
        "cp-child",
        4,
        std::slice::from_ref(&child_proof),
    );

    let parent_now = plan.parent;
    let owned = claim(&mut store, &parent_now, "parent", "claim-p", 5000, 100);
    let proof = crate::storage::work::test_support::evidence(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        "ev-p",
        5001,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        "cp-p",
        5002,
        std::slice::from_ref(&proof),
    );
    crate::storage::work::test_support::complete(
        &mut store,
        &parent_now,
        &owned,
        "parent",
        &proof,
        "done-p",
        5003,
    )
    .unwrap();

    // Enroll a machine alias via folder baseline so local activity is included in the
    // budget check.
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-a".into()),
    };
    let initial = store
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-a".into()),
            },
        )
        .unwrap();
    apply_tree(
        &mut store,
        &project,
        &initial.tree,
        false,
        Some("box-a"),
        "baseline-detach-expired",
        7,
    )
    .unwrap();

    // Seed 16 x 60 KiB decisions on the child, then pad so that the superseded
    // document with `"started"` is exact 1 MiB, meaning turning `"started"` into
    // `"abandoned"` (+2 bytes) pushes it to 1 MiB + 2 bytes.
    store
        .seed_native_decisions_for_budget_test(
            &project,
            child,
            16,
            "EXPIRED",
            'e',
            60 * 1024,
            &actor("architect/a"),
            at(10),
        )
        .unwrap();
    let exported = store
        .capture_task_documents(&project, &profile, [child])
        .unwrap();
    let crate::task_sync::CapturedTask::Present(mut probe_doc) =
        exported.documents.get(&child).unwrap().clone()
    else {
        panic!("expected child doc");
    };
    probe_doc.lifecycle = crate::WorkLifecycle::Superseded;
    probe_doc.superseded_by = Some(child);
    probe_doc.disposal_reason = Some("R".repeat(32));
    let current_bytes = crate::task_sync::pretty(&probe_doc).unwrap().len();
    let max_bytes = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let slack = max_bytes - current_bytes;
    let pad = slack.saturating_sub(240);
    record_decision(
        &mut store,
        &project,
        child,
        &"P".repeat(pad),
        "architect/a",
        "detach-expired-pad",
        20,
    );

    // Measure exact pre-event superseded doc size (still `"started"`) and choose
    // `reason` length so pre-event doc == MAX_FILE_BYTES exactly (`"abandoned"` adds +2).
    let exported2 = store
        .capture_task_documents(&project, &profile, [child])
        .unwrap();
    let crate::task_sync::CapturedTask::Present(mut probe_doc2) =
        exported2.documents.get(&child).unwrap().clone()
    else {
        panic!("expected child doc");
    };
    probe_doc2.lifecycle = crate::WorkLifecycle::Superseded;
    probe_doc2.superseded_by = Some(child);
    probe_doc2.disposal_reason = Some(String::new());
    let empty_reason_bytes = crate::task_sync::pretty(&probe_doc2).unwrap().len();
    let exact_reason_len = max_bytes - empty_reason_bytes;
    let child_now = store.get_work_item(child).unwrap();
    let err = store
        .detach_work(
            &crate::domain::DetachWorkRequest {
                project_id: project.clone(),
                work_id: child,
                expected_work_revision: child_now.revision,
                reason: "R".repeat(exact_reason_len),
                actor: actor("architect/a"),
                idempotency_key: "detach-exact-overflow".into(),
                detached_at: at(5100),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .expect_err("detach must refuse when started->abandoned pushes doc 2 bytes over 1 MiB");
    assert!(
        err.to_string().contains("1048576"),
        "expected 1 MiB refusal from post-event activity growth: {err}"
    );
    assert_eq!(
        store.get_work_item(child).unwrap().lifecycle,
        crate::WorkLifecycle::Open,
        "refused detach must roll back both disposal event and replacement root"
    );
}

#[test]
fn decision_only_import_reuses_admitted_activity_echoes_without_replaying_local_history() {
    use crate::storage::work::task_sync::activity::ACTIVITY_EVENT_VISITS;

    let project = ProjectId("decision-echo-activity-reuse".into());
    let mut store_a = SqliteStore::open_in_memory().unwrap();
    let mut store_b = SqliteStore::open_in_memory().unwrap();
    let created = store_a
        .create_work(
            &root_request(&project.0, "Task with released activity echoes", 0),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let work_id = created.work_id;

    // Host A publishes 6 released shareable activity episodes.
    let mut tick = 2i64;
    for cycle in 0..6usize {
        let item = store_a.get_work_item(work_id).unwrap();
        let held = claim(
            &mut store_a,
            &item,
            "worker/a",
            &format!("echo-claim-{cycle}"),
            tick,
            3600,
        );
        tick += 1;
        let item_after = store_a.get_work_item(work_id).unwrap();
        store_a
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: item_after.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: format!("released {cycle}"),
                    waiver_reason: Some("no work started".into()),
                    actor: actor("worker/a"),
                    idempotency_key: format!("echo-rel-{cycle}"),
                    released_at: at(tick),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        tick += 1;
    }

    let profile_a = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-a".into()),
    };
    let exported_a = store_a
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-a".into()),
            },
        )
        .unwrap();
    assert_eq!(exported_a.tree.tasks[0].activity["box-a"].len(), 6);
    apply_tree(
        &mut store_a,
        &project,
        &exported_a.tree,
        false,
        Some("box-a"),
        "a-base-1",
        tick,
    )
    .unwrap();

    // Host B imports A's tree and records only a portable decision.
    apply_tree(
        &mut store_b,
        &project,
        &exported_a.tree,
        false,
        Some("box-b"),
        "b-import-1",
        tick + 1,
    )
    .unwrap();
    let dec_id = record_decision(
        &mut store_b,
        &project,
        work_id,
        "Decision added on B while A activity echoes stay unchanged",
        "architect/b",
        "b-dec-1",
        tick + 2,
    );
    let exported_b = store_b
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-b".into()),
            },
        )
        .unwrap();

    // Host A imports B's decision-only incremental delta: unchanged echoes must trigger
    // ZERO local activity replay across both `validate_native_echoes` and post-apply check.
    let head_a = crate::storage::work::task_sync::folder_head::FolderHead {
        project_id: project.clone(),
        profile: profile_a.clone(),
        previous: None,
        reason: crate::storage::work::task_sync::folder_head::FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(
            &store_a.connection,
            &project,
        )
        .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(crate::storage::work::task_sync::folder_head::FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: crate::storage::work::task_sync::folder_head::FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store_a.begin_work_mutation().unwrap();
    let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head_a).unwrap();
    tx.commit().unwrap();
    let incoming_doc = exported_b.tree.tasks[0].clone();
    let changes = std::collections::BTreeMap::from([(work_id, Some(incoming_doc))]);
    let empty_shared = std::collections::BTreeMap::new();
    let empty_discarded = std::collections::BTreeSet::new();
    let empty_written = std::collections::BTreeMap::new();
    let empty_memories = std::collections::BTreeMap::new();
    let empty_mem_opts = std::collections::BTreeMap::new();
    ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
    store_a
        .apply_task_sync_folder_delta_with_confirmation(
            &crate::storage::work::task_sync::folder_import::FolderDeltaApply {
                project: &project,
                actor: &actor("sync/a"),
                profile: &profile_a,
                head: &head_id,
                incoming: crate::storage::work::task_sync::folder_head::FolderSource {
                    commit: "b".repeat(40),
                    inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                    task_count: 1,
                    task_bytes: 0,
                },
                changes: &changes,
                shared: &empty_shared,
                discarded: &empty_discarded,
                written: &empty_written,
                memories: &empty_memories,
                memory_options: &empty_mem_opts,
                dry_run: false,
                now: at(tick + 3),
            },
            None,
            crate::storage::work::task_sync::folder_import::FolderDeltaBasis::Caller,
            false,
            None,
            &std::collections::BTreeMap::new(),
            None,
            &std::collections::BTreeMap::new(),
            &crate::storage::work::task_sync::folder_import::PendingSelections::default(),
            |_| Ok::<(), StoreError>(()),
        )
        .unwrap();
    assert_eq!(
        ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get),
        0,
        "decision-only incremental import with unchanged admitted activity echoes must not replay local activity history"
    );
    let after_a = store_a.export_task_tree(&project).unwrap();
    assert_eq!(after_a.tasks[0].decisions.len(), 1);
    assert_eq!(after_a.tasks[0].decisions[0].id, dec_id);
    assert_eq!(
        after_a.tasks[0].decisions[0].body,
        "Decision added on B while A activity echoes stay unchanged"
    );

    // A tampered echo on the same task must still be caught and refused.
    let mut tampered = exported_b.tree.clone();
    let first_notice = tampered.tasks[0]
        .activity
        .get_mut("box-a")
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    first_notice.state_revision += 9;
    let tampered_res = apply_tree(
        &mut store_a,
        &project,
        &tampered,
        false,
        Some("box-a"),
        "a-import-tampered",
        tick + 4,
    )
    .unwrap();
    assert_eq!(
        tampered_res.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert_eq!(
        tampered_res.tasks[0].reason.as_deref(),
        Some("activity_conflict"),
        "expected activity_conflict refusal on tampered echo: {:?}",
        tampered_res.tasks[0]
    );
}

#[test]
fn counted_notes_enabled_export_skips_private_notes_and_run_feeds_while_preserving_omissions() {
    use crate::storage::work::task_sync::notes::NATIVE_NOTE_LOADS;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("counted-excluded-notes.db");
    let project = ProjectId("counted-excluded-notes".into());
    let work_id;
    let dec_id;
    {
        let mut store = SqliteStore::open(&db).unwrap();
        let created = store
            .create_work(
                &root_request(
                    &project.0,
                    "Notes-enabled counted export with private notes",
                    0,
                ),
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        work_id = created.work_id;
        let held = claim(&mut store, &created, "worker/a", "claim-priv", 1, 3600);

        // Accumulate 4 private referenced notes + 2 gates on the task (zero shareable notes).
        for i in 0..4usize {
            let item = store.get_work_item(work_id).unwrap();
            store
                .record_work_observation(
                    &crate::domain::RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: item.revision,
                        session_id: SessionId("reviewer/a".into()),
                        summary: format!("Private referenced note {i}"),
                        refs: vec![format!("src/private_{i}.rs")],
                        actor: crate::domain::non_holder_note_actor(actor("reviewer/a")),
                        idempotency_key: format!("priv-ref-{i}"),
                        recorded_at: at(2 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        for i in 0..2usize {
            let item = store.get_work_item(work_id).unwrap();
            store
                .record_gate_evidence(
                    &crate::domain::RecordGateEvidenceRequest {
                        work_id,
                        run_id: held.run_id,
                        expected_work_revision: item.revision,
                        holder: held.holder.clone(),
                        claim_id: held.claim_id,
                        claim_fence: held.fence,
                        name: format!("lint-{i}"),
                        failed: Vec::new(),
                        evidence_ref: None,
                        actor: actor("worker/a"),
                        recorded_at: at(20 + i as i64),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }

        dec_id = record_decision(
            &mut store,
            &project,
            work_id,
            "Decision captured with counted notes-enabled export without decoding private notes",
            "architect/a",
            "dec-notes-counted",
            30,
        );

        let profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("box-a".into()),
        };
        NATIVE_NOTE_LOADS.with(|c| c.set(0));
        let capture = store
            .capture_task_documents(&project, &profile, [work_id])
            .unwrap();
        assert_eq!(
            NATIVE_NOTE_LOADS.with(std::cell::Cell::get),
            0,
            "counted notes-enabled export must not decode excluded private notes or gates"
        );
        assert_eq!(capture.omissions.counts.get("references"), Some(&4));
        assert_eq!(capture.omissions.counts.get("gate"), Some(&2));
        let crate::task_sync::CapturedTask::Present(doc) = capture.documents.get(&work_id).unwrap()
        else {
            panic!("expected captured document");
        };
        assert_eq!(doc.decisions.len(), 1);
        assert_eq!(doc.decisions[0].id, dec_id);
        assert!(doc.notes.is_empty());

        // Verify doctor detects drift on `work_note_excluded_counts` and repair restores it.
        store
            .connection
            .execute("DELETE FROM work_note_excluded_counts", [])
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy());
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_note_excluded_counts:")),
            "doctor must detect work_note_excluded_counts drift: {:?}",
            report.invalid_work_records
        );
    }
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn unaliased_committed_head_reserves_budget_alias_and_alias_mismatch_skips_clean_shortcut() {
    use crate::domain::RecordWorkPlanningDecisionRequest;
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("unaliased-reserve.db");
    let mut store = SqliteStore::open(&db).unwrap();
    let project = ProjectId("unaliased-budget-reserve".into());
    let created = create_open(&mut store, &project, "Unaliased budget reservation task");
    let work_id = created.work_id;

    // Accumulate 6 local shareable claim/release episodes on an unaliased notes-off host.
    let mut tick = 10i64;
    for cycle in 0..6usize {
        let item = store.get_work_item(work_id).unwrap();
        let held = claim(
            &mut store,
            &item,
            "worker/u",
            &format!("unaliased-claim-{cycle}"),
            tick,
            3600,
        );
        tick += 1;
        let item_after = store.get_work_item(work_id).unwrap();
        store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: item_after.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: format!("released {cycle}"),
                    waiver_reason: Some("no work started".into()),
                    actor: actor("worker/u"),
                    idempotency_key: format!("unaliased-rel-{cycle}"),
                    released_at: at(tick),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        tick += 1;
    }

    // Export and admit a clean committed notes-off head with `origin_machine: None` (empty activity map).
    let unaliased_profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    let exported = store
        .export_task_tree_with_options(&project, &unaliased_profile.options())
        .unwrap();
    assert!(exported.tree.tasks[0].activity.is_empty());
    apply_tree(
        &mut store,
        &project,
        &exported.tree,
        false,
        None,
        "unaliased-base",
        tick,
    )
    .unwrap();
    let unaliased_head = FolderHead {
        project_id: project.clone(),
        profile: unaliased_profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "1".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "1".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &unaliased_head).unwrap();
    tx.commit().unwrap();

    // Measure the exact serialized task bytes when a 64-byte alias is later enabled vs unaliased.
    let max_alias = "a".repeat(64);
    let aliased_doc = store
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some(max_alias.clone()),
            },
        )
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    let unaliased_bytes = crate::task_sync::pretty(&exported.tree.tasks[0])
        .unwrap()
        .len();
    let aliased_bytes = crate::task_sync::pretty(&aliased_doc).unwrap().len();
    let activity_overhead = aliased_bytes - unaliased_bytes;
    assert!(
        activity_overhead > 2_000,
        "expected substantial 6-episode activity overhead, got {activity_overhead}"
    );

    // Fill decisions up to near 1 MiB, then pick a final candidate that fits without the
    // 64-byte alias activity reservation but exceeds 1 MiB once local activity is reserved.
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let chunk = "d".repeat(60_000);
    for idx in 0..17usize {
        record_decision(
            &mut store,
            &project,
            work_id,
            &chunk,
            "architect/u",
            &format!("unaliased-fill-{idx}"),
            tick + 1 + idx as i64,
        );
    }
    let current_aliased = store
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some(max_alias.clone()),
            },
        )
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .next()
        .unwrap();
    let current_aliased_bytes = crate::task_sync::pretty(&current_aliased).unwrap().len();
    let remaining_aliased = limit.saturating_sub(current_aliased_bytes);
    assert!(
        remaining_aliased > 1_000 && remaining_aliased + activity_overhead / 2 < 65_536,
        "remaining_aliased={remaining_aliased}, activity_overhead={activity_overhead}"
    );

    // Candidate larger than `remaining_aliased` (by half the activity overhead) would falsely pass
    // if the unaliased clean head skipped local activity reservation, so authoring MUST refuse it.
    let latest = store.get_work_item(work_id).unwrap();
    let oversize = "x".repeat(remaining_aliased + activity_overhead / 2);
    let err = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: latest.revision,
                session_id: SessionId("architect/u".into()),
                body: oversize,
                actor: actor("architect/u"),
                idempotency_key: "unaliased-oversize".into(),
                recorded_at: at(tick + 30),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("exceed the 1048576 byte sync limit"),
        "expected sync byte-limit refusal when unaliased committed head has local activity: {err}"
    );

    // Part B: With a committed aliased head for `box-a`, exporting under a DIFFERENT alias
    // `box-b` must NOT reuse `box-a`'s clean baseline shortcut and must still refuse alias drift.
    let box_a_profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-a".into()),
    };
    let exported_a = store
        .export_task_tree_with_options(&project, &box_a_profile.options())
        .unwrap();
    apply_tree(
        &mut store,
        &project,
        &exported_a.tree,
        false,
        Some("box-a"),
        "box-a-base",
        tick + 40,
    )
    .unwrap();
    let box_a_head = FolderHead {
        project_id: project.clone(),
        profile: box_a_profile,
        previous: Some(
            crate::storage::work::task_sync::folder_head::head_on(
                &store.connection,
                &project,
                &unaliased_profile,
            )
            .unwrap()
            .unwrap()
            .0,
        ),
        reason: FolderHeadReason::Export,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "2".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "2".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &box_a_head).unwrap();
    tx.commit().unwrap();

    let wrong_alias_err = store
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-b".into()),
            },
        )
        .unwrap_err();
    assert!(
        wrong_alias_err.to_string().contains("origin-machine alias"),
        "export under mismatched alias must refuse instead of hitting box-a clean shortcut: {wrong_alias_err}"
    );
}

#[test]
fn clean_baseline_coverage_skips_folder_head_decode_and_doctor_verifies_dirty_tasks() {
    use crate::domain::RecordWorkPlanningDecisionRequest;
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
        work::task_sync::{
            activity::ACTIVITY_EVENT_VISITS, folder_head::FOLDER_HEAD_DECODES,
            shared::BUDGET_ACTIVITY_EVENT_DECODES,
        },
    };

    let measure = |dirty_count: usize| -> (u64, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("clean-coverage.db");
        let mut store = SqliteStore::open(&db).unwrap();
        let project = ProjectId("clean-coverage-scaling".into());
        let work = create_open(&mut store, &project, "Clean unchanged task");
        let work_id = work.work_id;
        let held = claim(&mut store, &work, "worker/c", "clean-cov-claim", 1, 3600);
        let after_claim = store.get_work_item(work_id).unwrap();
        store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: after_claim.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: "done".into(),
                    waiver_reason: Some("no work started".into()),
                    actor: actor("worker/c"),
                    idempotency_key: "clean-cov-rel".into(),
                    released_at: at(2),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-clean".into()),
        };
        let exported = store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap();
        apply_tree(
            &mut store,
            &project,
            &exported.tree,
            false,
            Some("box-clean"),
            "clean-cov-base",
            3,
        )
        .unwrap();

        let mut unexported = std::collections::BTreeSet::new();
        let mut pending = std::collections::BTreeMap::new();
        for idx in 0..dirty_count {
            unexported.insert(WorkId::new());
            pending.insert(WorkId::new(), Some(format!("pending-{idx}")));
        }
        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1 + (dirty_count as u64 * 2),
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "e".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1 + (dirty_count as u64 * 2),
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "e".repeat(40),
            },
            pending,
            unexported,
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();

        // Advancing the folder head with an unchanged dirty set (pending + unexported)
        // must perform ZERO SQL writes to `work_task_sync_folder_head_dirty_tasks`.
        let mut head_same = head.clone();
        head_same.previous = Some(head_id.clone());
        head_same.reason = FolderHeadReason::Export;
        head_same.decision_position = Some(1);
        crate::storage::work::cost::start();
        let tx = store.begin_work_mutation().unwrap();
        let head_same_id =
            crate::storage::work::task_sync::folder_head::append_on(&tx, &head_same).unwrap();
        tx.commit().unwrap();
        let same_cost = crate::storage::work::cost::finish();
        assert!(
            same_cost["total"]["sql"]
                .get("folder_head_dirty_delete")
                .is_none()
                && same_cost["total"]["sql"]
                    .get("folder_head_dirty_insert")
                    .is_none(),
            "unchanged dirty backlog must perform zero dirty-task SQL writes: {same_cost}"
        );

        // Clearing one unexported task must delete ONLY that single row (zero inserts).
        let mut head_one_less = head_same.clone();
        head_one_less.previous = Some(head_same_id);
        let removed_id = *head_one_less.unexported.iter().next().unwrap();
        head_one_less.unexported.remove(&removed_id);
        head_one_less.decision_position = Some(2);
        crate::storage::work::cost::start();
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head_one_less).unwrap();
        tx.commit().unwrap();
        let one_less_cost = crate::storage::work::cost::finish();
        assert_eq!(
            one_less_cost["total"]["sql"]
                .get("folder_head_dirty_delete")
                .and_then(|e| e["calls"].as_u64()),
            Some(1),
            "removing one dirty task must execute exactly 1 delete: {one_less_cost}"
        );
        assert!(
            one_less_cost["total"]["sql"]
                .get("folder_head_dirty_insert")
                .is_none(),
            "removing one dirty task must execute 0 inserts: {one_less_cost}"
        );

        let latest = store.get_work_item(work_id).unwrap();
        FOLDER_HEAD_DECODES.with(|c| c.set(0));
        ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
        BUDGET_ACTIVITY_EVENT_DECODES.with(|c| c.set(0));
        crate::storage::work::cost::start();
        store
            .record_work_planning_decision(
                &RecordWorkPlanningDecisionRequest {
                    project_id: project.clone(),
                    work_id,
                    expected_work_revision: latest.revision,
                    session_id: SessionId("arch/clean".into()),
                    body: "Authoring uses keyed folder_head_clean_coverage without decoding FolderHead".into(),
                    actor: actor("arch/clean"),
                    idempotency_key: "clean-cov-dec".into(),
                    recorded_at: at(10),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        assert_eq!(
            FOLDER_HEAD_DECODES.with(std::cell::Cell::get),
            0,
            "decision authoring must not deserialize FolderHead when checking clean coverage"
        );
        assert_eq!(ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get), 0);
        assert_eq!(BUDGET_ACTIVITY_EVENT_DECODES.with(std::cell::Cell::get), 0);
        let steps = cost["total"]["sql"]
            .get("folder_head_clean_coverage")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            steps > 0,
            "expected folder_head_clean_coverage SQL probe: {cost}"
        );
        assert!(store.verify_all().unwrap().is_healthy());
        (steps, dir, db)
    };

    let (steps_small, _dir_small, _db_small) = measure(2);
    let (steps_large, _dir_large, db_large) = measure(40);
    assert_eq!(
        steps_large, steps_small,
        "folder_head_clean_coverage VM steps must be constant across unrelated pending/unexported tasks (2 vs 40): small={steps_small}, large={steps_large}"
    );

    // Doctor must detect drift on BOTH `work_task_sync_folder_head_dirty_tasks` and
    // `work_task_sync_folder_head_profiles.disk_committed`, and explicit repair restores health.
    {
        let store = SqliteStore::open(&db_large).unwrap();
        store
            .connection
            .execute("DELETE FROM work_task_sync_folder_head_dirty_tasks", [])
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy());
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_task_sync_folder_head_dirty_tasks:")),
            "doctor must detect work_task_sync_folder_head_dirty_tasks drift: {:?}",
            report.invalid_work_records
        );
    }
    assert!(
        SqliteStore::repair_rebuildable_projections(&db_large)
            .unwrap()
            .is_healthy()
    );
    {
        let store = SqliteStore::open(&db_large).unwrap();
        store
            .connection
            .execute(
                "UPDATE work_task_sync_folder_head_profiles SET disk_committed = 0",
                [],
            )
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy());
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|msg| msg.contains("work_task_sync_folder_head_profiles:")),
            "doctor must detect disk_committed drift on work_task_sync_folder_head_profiles: {:?}",
            report.invalid_work_records
        );
    }
    assert!(
        SqliteStore::repair_rebuildable_projections(&db_large)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db_large).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn counted_notes_enabled_export_reports_legacy_restored_omissions_in_constant_time() {
    let measure = |layers: usize| -> u64 {
        let project = ProjectId(format!("counted-legacy-restored-{layers}"));
        let mut current = SqliteStore::open_in_memory().unwrap();
        let created = create_open(&mut current, &project, "Multi-layer legacy restored task");
        let work_id = created.work_id;
        for layer in 0..layers {
            let item = current.get_work_item(work_id).unwrap();
            current
                .record_work_observation(
                    &crate::domain::RecordWorkObservationRequest {
                        status: false,
                        project_id: project.clone(),
                        work_id,
                        expected_work_revision: item.revision,
                        session_id: SessionId("worker/r".into()),
                        summary: format!("Legacy shareable observation layer {layer}"),
                        refs: Vec::new(),
                        actor: crate::domain::non_holder_note_actor(actor("worker/r")),
                        idempotency_key: format!("legacy-layer-{layer}"),
                        recorded_at: at(10 + layer as i64 * 10),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let snapshot = current
                .save_work_graph_snapshot(
                    &project,
                    &actor("saver"),
                    None,
                    crate::WorkGraphSnapshotDestinationKind::Stdout,
                    at(15 + layer as i64 * 10),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let mut next_store = SqliteStore::open_in_memory().unwrap();
            next_store
                .load_work_graph_snapshot(
                    &project,
                    &actor("loader"),
                    &serde_json::to_vec(&snapshot.document).unwrap(),
                    false,
                    at(16 + layer as i64 * 10),
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            current = next_store;
        }
        let dec_id = record_decision(
            &mut current,
            &project,
            work_id,
            "Decision exported from multi-layer restored task",
            "architect/r",
            "dec-legacy-restored",
            500,
        );
        let profile = ExportProfile {
            include_notes: true,
            origin_machine: Some("box-r".into()),
        };
        crate::storage::work::cost::start();
        let capture = current
            .capture_task_documents(&project, &profile, [work_id])
            .unwrap();
        let cost = crate::storage::work::cost::finish();
        assert_eq!(
            capture
                .omissions
                .counts
                .get("legacy note without original id")
                .copied(),
            Some(layers)
        );
        let crate::task_sync::CapturedTask::Present(doc) = capture.documents.get(&work_id).unwrap()
        else {
            panic!("expected captured document");
        };
        assert_eq!(doc.decisions.len(), 1);
        assert_eq!(doc.decisions[0].id, dec_id);
        assert!(doc.notes.is_empty());
        assert!(current.verify_all().unwrap().is_healthy());
        let steps = cost["total"]["sql"]
            .get("durable_episode_bounds")
            .and_then(|entry| entry["vm_steps"].as_u64())
            .unwrap_or(0);
        assert!(
            steps > 0,
            "expected durable_episode_bounds SQL cost probe to be recorded: {cost}"
        );
        steps
    };

    let steps_small = measure(2);
    let steps_large = measure(10);
    assert!(steps_small > 0);
    assert_eq!(
        steps_large, steps_small,
        "counted notes-enabled export must count legacy restored omissions in O(1) without scanning work_restored_records layers: small={steps_small}, large={steps_large}"
    );
}

#[test]
fn incoming_reported_outcome_reserves_dormant_local_claim_abandoned_transition_in_budget() {
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let project = ProjectId("reported-outcome-abandoned-budget".into());
    let mut producer = SqliteStore::open_in_memory().unwrap();
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    let created = create_open(
        &mut producer,
        &project,
        "Reported outcome dormant claim task",
    );
    let work_id = created.work_id;

    // Share initial open task from producer to receiver.
    let init = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap();
    apply_tree(
        &mut producer,
        &project,
        &init.tree,
        false,
        Some("box-p"),
        "prod-init",
        1,
    )
    .unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &init.tree,
        false,
        Some("box-r"),
        "recv-init",
        2,
    )
    .unwrap();
    let recv_head = FolderHead {
        project_id: project.clone(),
        profile: ExportProfile {
            include_notes: false,
            origin_machine: Some("box-r".into()),
        },
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(
            &receiver.connection,
            &project,
        )
        .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = receiver.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &recv_head).unwrap();
    tx.commit().unwrap();

    // Receiver claims the task with a short lease that will be expired (dormant) when
    // producer's reported outcome arrives.
    let recv_item = receiver.get_work_item(work_id).unwrap();
    receiver
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id,
                expected_run_id: recv_item.active_run_id,
                expected_work_revision: recv_item.revision,
                holder: SessionId("worker/r".into()),
                ttl_seconds: 60,
                actor: actor("worker/r"),
                idempotency_key: "recv-claim".into(),
                claimed_at: at(3),
                recovery_reason: None,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Producer fills decisions close to 1 MiB, then disposes (cancels) the task so the
    // incoming document reports a non-Open lifecycle.
    let chunk = "k".repeat(60_000);
    for idx in 0..17usize {
        record_decision(
            &mut producer,
            &project,
            work_id,
            &chunk,
            "architect/p",
            &format!("prod-fill-{idx}"),
            10 + idx as i64,
        );
    }
    let prod_item = producer.get_work_item(work_id).unwrap();
    producer
        .dispose_work(
            &crate::domain::DisposeWorkRequest {
                work_id,
                expected_work_revision: prod_item.revision,
                disposition: crate::domain::WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "superseded externally".into(),
                actor: actor("architect/p"),
                idempotency_key: "prod-cancel".into(),
                disposed_at: at(40),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Measure exact merged document size with receiver's Started notice vs Abandoned notice.
    let recv_started_activity = receiver
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-r".into()),
            },
        )
        .unwrap()
        .tree
        .tasks[0]
        .activity
        .clone();
    assert_eq!(
        recv_started_activity["box-r"]
            .values()
            .next()
            .unwrap()
            .state,
        crate::task_sync::activity::ActivityState::Started
    );
    let mut probe_doc = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap()
        .tree
        .tasks[0]
        .clone();
    probe_doc.activity = recv_started_activity;
    let dummy_id = crate::ObjectId::from_stored("f".repeat(64)).unwrap();
    probe_doc
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: dummy_id,
            body: String::new(),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/p".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(41),
        });
    probe_doc.decisions.sort_by(|a, b| a.id.cmp(&b.id));
    let base_with_empty_dec = crate::task_sync::pretty(&probe_doc).unwrap().len();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    // Exact body size where Started form is `limit` (1_048_576), so post-apply Abandoned
    // form ("abandoned" = +2 bytes over "started") would be `limit + 2` (1_048_578 > limit)!
    let exact_started_body_len = limit - base_with_empty_dec;
    assert!(exact_started_body_len > 100 && exact_started_body_len < 65_536);

    // Construct the incoming tree with that exact-Started-fit decision.
    let mut incoming_over = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap()
        .tree;
    let dec_over_id = crate::ObjectId::from_stored("f".repeat(64)).unwrap();
    incoming_over.tasks[0]
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: dec_over_id.clone(),
            body: "z".repeat(exact_started_body_len),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/p".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(41),
        });
    incoming_over.tasks[0]
        .decisions
        .sort_by(|a, b| a.id.cmp(&b.id));

    // At minute 100 (lease at minute 3 + 60s has expired), importing the reported Cancelled
    // outcome MUST refuse/hold with `decision_size_limit` because closing the dormant local
    // claim transitions Started -> Abandoned (+2 bytes), pushing the file to 1_048_578 > 1 MiB.
    let res_over = apply_tree(
        &mut receiver,
        &project,
        &incoming_over,
        false,
        Some("box-r"),
        "recv-over",
        100,
    )
    .unwrap();
    assert_eq!(
        res_over.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused,
        "incoming reported outcome that would exceed 1 MiB once dormant claim transitions to Abandoned must refuse: {:?}",
        res_over.tasks[0]
    );
    assert!(
        res_over.tasks[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("decision_size_limit"),
        "expected decision_size_limit refusal: {:?}",
        res_over.tasks[0]
    );

    // Shrinking the decision by 2 bytes makes the post-apply Abandoned form fit exactly at 1 MiB,
    // so it applies cleanly and re-exports within `MAX_FILE_BYTES`.
    let mut incoming_fit = incoming_over;
    incoming_fit.tasks[0]
        .decisions
        .iter_mut()
        .find(|d| d.id == dec_over_id)
        .unwrap()
        .body = "z".repeat(exact_started_body_len - 2);
    let res_fit = apply_tree(
        &mut receiver,
        &project,
        &incoming_fit,
        false,
        Some("box-r"),
        "recv-fit",
        101,
    )
    .unwrap();
    assert_eq!(
        res_fit.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "decision fitting within 1 MiB after Abandoned transition must apply: {:?}",
        res_fit.tasks[0]
    );
    let exported_after = receiver
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-r".into()),
            },
        )
        .unwrap();
    let encoded_after = crate::task_sync::pretty(&exported_after.tree.tasks[0]).unwrap();
    assert_eq!(
        exported_after.tree.tasks[0].activity["box-r"]
            .values()
            .next()
            .unwrap()
            .state,
        crate::task_sync::activity::ActivityState::Abandoned
    );
    assert!(
        encoded_after.len() <= limit,
        "post-apply export must stay within MAX_FILE_BYTES ({} <= {limit})",
        encoded_after.len()
    );
}

#[test]
fn default_held_overlap_without_comparison_dir_skips_operand_budget_serialization() {
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
        work::task_sync::folder_import::{
            COMPARISON_BUDGET_CHARGES, FolderDeltaApply, FolderDeltaBasis, PendingSelections,
        },
    };

    let project = ProjectId("default-held-overlap-no-charge".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let created = create_open(&mut store, &project, "Base title");
    let work_id = created.work_id;
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-a".into()),
    };
    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap();
    apply_tree(
        &mut store,
        &project,
        &exported.tree,
        false,
        Some("box-a"),
        "overlap-base",
        1,
    )
    .unwrap();
    let mut head = FolderHead {
        project_id: project.clone(),
        profile: profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    head.pending.insert(work_id, Some("held".into()));
    let tx = store.begin_work_mutation().unwrap();
    let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Local competing planning edit (no live run) + remote competing planning edit.
    let item = store.get_work_item(work_id).unwrap();
    store
        .revise_work(
            &crate::domain::ReviseWorkRequest {
                work_id,
                expected_revision: item.revision,
                authority: crate::domain::WorkPlanningAuthority::Project,
                patch: crate::domain::WorkRevisionPatch {
                    title: Some("Local competing title".into()),
                    ..Default::default()
                },
                actor: actor("architect/a"),
                idempotency_key: "overlap-local".into(),
                updated_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut incoming_doc = exported.tree.tasks[0].clone();
    incoming_doc.title = "Remote competing title".into();
    let changes = std::collections::BTreeMap::from([(work_id, Some(incoming_doc))]);
    let empty_shared = std::collections::BTreeMap::new();
    let empty_discarded = std::collections::BTreeSet::new();
    let empty_written = std::collections::BTreeMap::new();
    let empty_memories = std::collections::BTreeMap::new();
    let empty_mem_opts = std::collections::BTreeMap::new();

    // Without `--comparison-dir` (and not constructing an isolated Sync resolution),
    // default held-overlap reporting must NOT call `retain_comparison` / `ComparisonBudget::charge`.
    COMPARISON_BUDGET_CHARGES.with(|c| c.set(0));
    let outcome = store
        .apply_task_sync_folder_delta_with_confirmation(
            &FolderDeltaApply {
                project: &project,
                actor: &actor("sync/a"),
                profile: &profile,
                head: &head_id,
                incoming: FolderSource {
                    commit: "b".repeat(40),
                    inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                    task_count: 1,
                    task_bytes: 0,
                },
                changes: &changes,
                shared: &empty_shared,
                discarded: &empty_discarded,
                written: &empty_written,
                memories: &empty_memories,
                memory_options: &empty_mem_opts,
                dry_run: true,
                now: at(3),
            },
            None,
            FolderDeltaBasis::Caller,
            false,
            None,
            &std::collections::BTreeMap::new(),
            None,
            &std::collections::BTreeMap::new(),
            &PendingSelections::default(),
            |_| Ok::<(), StoreError>(()),
        )
        .unwrap();
    assert_eq!(
        COMPARISON_BUDGET_CHARGES.with(std::cell::Cell::get),
        0,
        "default held overlap reporting without --comparison-dir must not serialize operands into ComparisonBudget"
    );
    assert_eq!(
        outcome.result.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Held
    );
    let detail = outcome.result.tasks[0].detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("metadata_only") && !detail.contains("Local competing title"),
        "default held overlap must emit metadata_only without operand text: {detail}"
    );
}

#[test]
fn counted_decision_only_export_reuses_clean_baseline_activity_and_preserves_excluded_omissions() {
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
        work::task_sync::activity::ACTIVITY_EVENT_VISITS,
    };

    let project = ProjectId("counted-clean-activity-reuse".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let created = create_open(&mut store, &project, "Counted clean baseline activity task");
    let work_id = created.work_id;

    // Accumulate 6 shareable claim/release episodes AND 3 excluded-author episodes.
    let mut tick = 10i64;
    for cycle in 0..6usize {
        let item = store.get_work_item(work_id).unwrap();
        let held = claim(
            &mut store,
            &item,
            "worker/clean",
            &format!("counted-share-claim-{cycle}"),
            tick,
            3600,
        );
        tick += 1;
        let after = store.get_work_item(work_id).unwrap();
        store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: after.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: format!("done {cycle}"),
                    waiver_reason: Some("no work started".into()),
                    actor: actor("worker/clean"),
                    idempotency_key: format!("counted-share-rel-{cycle}"),
                    released_at: at(tick),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        tick += 1;
    }
    let mut excluded_actor = actor("worker/excl");
    excluded_actor.actor_id = "C:\\Users\\alice\\agent".into();
    for cycle in 0..3usize {
        let item = store.get_work_item(work_id).unwrap();
        let held = store
            .claim_work(
                &crate::domain::ClaimWorkRequest {
                    work_id,
                    expected_run_id: item.active_run_id,
                    expected_work_revision: item.revision,
                    holder: SessionId("worker/excl".into()),
                    ttl_seconds: 3600,
                    actor: excluded_actor.clone(),
                    idempotency_key: format!("counted-excl-claim-{cycle}"),
                    claimed_at: at(tick),
                    recovery_reason: None,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        tick += 1;
        let after = store.get_work_item(work_id).unwrap();
        store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: held.run_id,
                    expected_work_revision: after.revision,
                    holder: held.holder,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    reason: format!("excl {cycle}"),
                    waiver_reason: Some("no work started".into()),
                    actor: excluded_actor.clone(),
                    idempotency_key: format!("counted-excl-rel-{cycle}"),
                    released_at: at(tick),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        tick += 1;
    }

    // Export, admit baseline, and record a clean committed FolderHead under `box-c`.
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-c".into()),
    };
    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap();
    assert_eq!(exported.tree.tasks[0].activity["box-c"].len(), 6);
    apply_tree(
        &mut store,
        &project,
        &exported.tree,
        false,
        Some("box-c"),
        "counted-clean-base",
        tick,
    )
    .unwrap();
    let head = FolderHead {
        project_id: project.clone(),
        profile: profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "f".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "f".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Append ONLY a portable decision; counted export must reuse admitted activity with
    // ZERO local activity event visits while still reporting exact excluded omissions.
    let dec_id = record_decision(
        &mut store,
        &project,
        work_id,
        "Decision exported via counted capture without replaying closed episodes",
        "architect/c",
        "counted-clean-dec",
        tick + 10,
    );
    ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
    let capture = store
        .capture_task_documents(&project, &profile, [work_id])
        .unwrap();
    assert_eq!(
        ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get),
        0,
        "counted decision-only export on clean committed head must reuse admitted activity without replaying local events"
    );
    assert_eq!(
        capture.activity_omissions.counts.values().sum::<usize>(),
        3,
        "counted export must preserve exact excluded-author activity omission count: {:?}",
        capture.activity_omissions.counts
    );
    let crate::task_sync::CapturedTask::Present(doc) = capture.documents.get(&work_id).unwrap()
    else {
        panic!("expected captured document");
    };
    assert_eq!(doc.activity["box-c"].len(), 6);
    assert_eq!(doc.decisions.len(), 1);
    assert_eq!(doc.decisions[0].id, dec_id);
}

#[test]
fn counted_clean_baseline_export_matches_replay_omissions_after_excluded_handoff() {
    use crate::domain::{AcceptWorkHandoffRequest, OfferWorkHandoffRequest};
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
        work::task_sync::activity::ACTIVITY_EVENT_VISITS,
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("excluded-handoff-omissions.db");
    let project = ProjectId("excluded-handoff-omissions".into());
    {
        let mut store = SqliteStore::open(&db).unwrap();
        let created = create_open(&mut store, &project, "Excluded handoff omission task");
        let work_id = created.work_id;

        // Shareable holder claims, then hands off to an excluded-author successor, who releases.
        let item = store.get_work_item(work_id).unwrap();
        let claim1 = claim(&mut store, &item, "worker/share", "eh-claim-1", 2, 3600);
        let offer = store
            .offer_work_handoff(
                &OfferWorkHandoffRequest {
                    work_id,
                    run_id: claim1.run_id,
                    expected_work_revision: item.revision,
                    claim_id: claim1.claim_id,
                    claim_fence: claim1.fence,
                    from: SessionId("worker/share".into()),
                    to: SessionId("worker/excl".into()),
                    ttl_seconds: 3600,
                    checkpoint_summary: "handoff to excluded successor".into(),
                    actor: actor("worker/share"),
                    idempotency_key: "eh-offer-1".into(),
                    offered_at: at(3),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let mut excl_actor = actor("worker/excl");
        excl_actor.actor_id = "C:\\Users\\alice\\agent".into();
        let claim2 = store
            .accept_work_handoff(
                &AcceptWorkHandoffRequest {
                    work_id,
                    offer_id: offer.offer_id,
                    to: SessionId("worker/excl".into()),
                    actor: excl_actor.clone(),
                    idempotency_key: "eh-accept-1".into(),
                    accepted_at: at(4),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let after_handoff = store.get_work_item(work_id).unwrap();
        store
            .release_work(
                &crate::domain::ReleaseWorkRequest {
                    work_id,
                    run_id: claim2.run_id,
                    expected_work_revision: after_handoff.revision,
                    holder: claim2.holder,
                    claim_id: claim2.claim_id,
                    claim_fence: claim2.fence,
                    reason: "done".into(),
                    waiver_reason: Some("no work started".into()),
                    actor: excl_actor,
                    idempotency_key: "eh-rel-1".into(),
                    released_at: at(5),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();

        let profile = ExportProfile {
            include_notes: false,
            origin_machine: Some("box-h".into()),
        };

        // 1. Replay path (before clean baseline covers the task): must count the excluded
        //    handoff successor EXACTLY ONCE (no double-counting).
        let before_capture = store
            .capture_task_documents(&project, &profile, [work_id])
            .unwrap();
        assert_eq!(
            before_capture
                .activity_omissions
                .counts
                .values()
                .sum::<usize>(),
            1,
            "replay path must count excluded handoff successor exactly once: {:?}",
            before_capture.activity_omissions.counts
        );
        let crate::task_sync::CapturedTask::Present(before_doc) =
            before_capture.documents.get(&work_id).unwrap()
        else {
            panic!("expected captured document");
        };
        assert_eq!(before_doc.activity["box-h"].len(), 1);

        // 2. Admit baseline + clean committed FolderHead, then append ONLY a portable decision.
        let exported = store
            .export_task_tree_with_options(&project, &profile.options())
            .unwrap();
        apply_tree(
            &mut store,
            &project,
            &exported.tree,
            false,
            Some("box-h"),
            "eh-base",
            6,
        )
        .unwrap();
        let head = FolderHead {
            project_id: project.clone(),
            profile: profile.clone(),
            previous: None,
            reason: FolderHeadReason::Bootstrap,
            cut: crate::storage::work::task_sync::producing_origin::cut_on(
                &store.connection,
                &project,
            )
            .unwrap(),
            decision_position: None,
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
            source: Some(FolderSource {
                commit: "1".repeat(40),
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
            }),
            disk: FolderDisk::Committed {
                commit: "1".repeat(40),
            },
            pending: std::collections::BTreeMap::new(),
            unexported: std::collections::BTreeSet::new(),
            exported: std::collections::BTreeMap::new(),
            rewritten: false,
        };
        let tx = store.begin_work_mutation().unwrap();
        crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
        tx.commit().unwrap();
        let dec_id = record_decision(
            &mut store,
            &project,
            work_id,
            "Decision after excluded handoff must keep identical omission counts",
            "architect/h",
            "eh-dec",
            10,
        );

        // 3. Clean-baseline path: ZERO local activity replay AND exact identical omission counts!
        ACTIVITY_EVENT_VISITS.with(|c| c.set(0));
        let after_capture = store
            .capture_task_documents(&project, &profile, [work_id])
            .unwrap();
        assert_eq!(
            ACTIVITY_EVENT_VISITS.with(std::cell::Cell::get),
            0,
            "clean-baseline counted export must not replay local activity events"
        );
        assert_eq!(
            after_capture.activity_omissions.counts, before_capture.activity_omissions.counts,
            "clean-baseline counted export must match replay omissions after excluded handoff"
        );
        let crate::task_sync::CapturedTask::Present(after_doc) =
            after_capture.documents.get(&work_id).unwrap()
        else {
            panic!("expected captured document");
        };
        assert_eq!(after_doc.activity["box-h"].len(), 1);
        assert_eq!(after_doc.decisions.len(), 1);
        assert_eq!(after_doc.decisions[0].id, dec_id);
        assert!(store.verify_all().unwrap().is_healthy());
    }
    assert!(
        SqliteStore::repair_rebuildable_projections(&db)
            .unwrap()
            .is_healthy()
    );
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
}

#[test]
fn incoming_reported_outcome_closes_only_current_episode_leaving_earlier_recovered_started_intact()
{
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let project = ProjectId("reported-outcome-recovered-started-exact".into());
    let mut producer = SqliteStore::open_in_memory().unwrap();
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    let created = create_open(&mut producer, &project, "Recovered claim reported outcome");
    let work_id = created.work_id;

    let init = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap();
    apply_tree(
        &mut producer,
        &project,
        &init.tree,
        false,
        Some("box-p"),
        "rec-prod-init",
        1,
    )
    .unwrap();
    apply_tree(
        &mut receiver,
        &project,
        &init.tree,
        false,
        Some("box-r"),
        "rec-recv-init",
        2,
    )
    .unwrap();
    let recv_head = FolderHead {
        project_id: project.clone(),
        profile: ExportProfile {
            include_notes: false,
            origin_machine: Some("box-r".into()),
        },
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(
            &receiver.connection,
            &project,
        )
        .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = receiver.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &recv_head).unwrap();
    tx.commit().unwrap();

    // Receiver claims once (episode 1, expires at minute 4), then recovers the expired
    // claim with episode 2 (at minute 10, expires at minute 11). Both stay `Started`.
    let r1 = receiver.get_work_item(work_id).unwrap();
    receiver
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id,
                expected_run_id: r1.active_run_id,
                expected_work_revision: r1.revision,
                holder: SessionId("worker/old".into()),
                ttl_seconds: 60,
                actor: actor("worker/old"),
                idempotency_key: "rec-claim-1".into(),
                claimed_at: at(3),
                recovery_reason: None,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let r2 = receiver.get_work_item(work_id).unwrap();
    receiver
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id,
                expected_run_id: r2.active_run_id,
                expected_work_revision: r2.revision,
                holder: SessionId("worker/new".into()),
                ttl_seconds: 60,
                actor: actor("worker/new"),
                idempotency_key: "rec-claim-2".into(),
                claimed_at: at(70),
                recovery_reason: Some("recover expired claim".into()),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Verify receiver currently has TWO local `Started` episodes under `box-r`.
    let recv_activity = receiver
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-r".into()),
            },
        )
        .unwrap()
        .tree
        .tasks[0]
        .activity
        .clone();
    assert_eq!(recv_activity["box-r"].len(), 2);
    assert!(
        recv_activity["box-r"]
            .values()
            .all(|n| n.state == crate::task_sync::activity::ActivityState::Started)
    );

    // Producer fills decisions close to 1 MiB and cancels the task.
    let chunk = "m".repeat(60_000);
    for idx in 0..17usize {
        record_decision(
            &mut producer,
            &project,
            work_id,
            &chunk,
            "architect/p",
            &format!("rec-fill-{idx}"),
            20 + idx as i64,
        );
    }
    let prod_item = producer.get_work_item(work_id).unwrap();
    producer
        .dispose_work(
            &crate::domain::DisposeWorkRequest {
                work_id,
                expected_work_revision: prod_item.revision,
                disposition: crate::domain::WorkDisposition::Cancelled,
                replacement_id: None,
                reason: "cancelled externally".into(),
                actor: actor("architect/p"),
                idempotency_key: "rec-cancel".into(),
                disposed_at: at(50),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Measure exact post-apply document size where ONLY the current episode transitions to
    // Abandoned (+2 bytes) while the earlier recovered episode stays Started (+0 bytes).
    let mut probe_doc = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap()
        .tree
        .tasks[0]
        .clone();
    probe_doc.activity = recv_activity;
    let dec_id = crate::ObjectId::from_stored("f".repeat(64)).unwrap();
    probe_doc
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: dec_id.clone(),
            body: String::new(),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/p".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(51),
        });
    probe_doc.decisions.sort_by(|a, b| a.id.cmp(&b.id));
    let base_both_started = crate::task_sync::pretty(&probe_doc).unwrap().len();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    // Exact body size where closing ONLY episode 2 (+2 bytes) fits at EXACTLY `limit`,
    // whereas falsely closing BOTH episodes (+4 bytes) would exceed `limit` by 2 bytes!
    let exact_one_abandoned_body_len = limit - base_both_started - 2;
    assert!(exact_one_abandoned_body_len > 100 && exact_one_abandoned_body_len < 65_536);

    // 1. One byte over (`+1` -> `limit + 1`) MUST refuse with `decision_size_limit`.
    let mut incoming_over = producer
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-p".into()),
            },
        )
        .unwrap()
        .tree;
    incoming_over.tasks[0]
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: dec_id.clone(),
            body: "q".repeat(exact_one_abandoned_body_len + 1),
            author: crate::task_sync::SharedActor {
                actor_id: "architect/p".into(),
                actor_kind: "agent".into(),
            },
            recorded_at: at(51),
        });
    incoming_over.tasks[0]
        .decisions
        .sort_by(|a, b| a.id.cmp(&b.id));
    let res_over = apply_tree(
        &mut receiver,
        &project,
        &incoming_over,
        false,
        Some("box-r"),
        "rec-over",
        200,
    )
    .unwrap();
    assert_eq!(
        res_over.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Refused
    );
    assert!(
        res_over.tasks[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("decision_size_limit")
    );

    // 2. Exact-fit (`exact_one_abandoned_body_len`) MUST apply cleanly (NOT falsely held by
    //    simulating closure of the earlier recovered Started episode!).
    let mut incoming_exact = incoming_over;
    incoming_exact.tasks[0]
        .decisions
        .iter_mut()
        .find(|d| d.id == dec_id)
        .unwrap()
        .body = "q".repeat(exact_one_abandoned_body_len);
    let res_exact = apply_tree(
        &mut receiver,
        &project,
        &incoming_exact,
        false,
        Some("box-r"),
        "rec-exact",
        201,
    )
    .unwrap();
    assert_eq!(
        res_exact.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "valid reported outcome fitting at exact 1 MiB with one earlier recovered Started episode must apply: {:?}",
        res_exact.tasks[0]
    );
    let exported_after = receiver
        .export_task_tree_with_options(
            &project,
            &crate::task_sync::TaskSyncExportOptions {
                include_notes: false,
                origin_machine: Some("box-r".into()),
            },
        )
        .unwrap();
    let encoded_after = crate::task_sync::pretty(&exported_after.tree.tasks[0]).unwrap();
    assert_eq!(
        encoded_after.len(),
        limit,
        "post-apply document must fit at exact MAX_FILE_BYTES (1 Started + 1 Abandoned)"
    );
    let states: Vec<_> = exported_after.tree.tasks[0].activity["box-r"]
        .values()
        .map(|n| n.state)
        .collect();
    assert_eq!(
        states
            .iter()
            .filter(|s| **s == crate::task_sync::activity::ActivityState::Started)
            .count(),
        1
    );
    assert_eq!(
        states
            .iter()
            .filter(|s| **s == crate::task_sync::activity::ActivityState::Abandoned)
            .count(),
        1
    );
}

#[test]
fn notes_on_decision_budget_drops_superseded_completion_notes_on_authoring_and_import() {
    use crate::domain::{CheckpointWorkRequest, RecordWorkEvidenceRequest, ReopenWorkRequest};
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();

    // Part A: Reopened task with an admitted completion-text correction that supersedes
    // a 50 KiB shareable completion note. Actual export omits that note, so authoring a
    // decision near 1 MiB MUST succeed (and export <= 1 MiB) instead of charging the note.
    let project_a = ProjectId("budget-superseded-note-author".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let created = create_open(&mut store, &project_a, "Superseded note authoring budget");
    let work_id = created.work_id;
    let held = claim(&mut store, &created, "worker/s", "sup-claim-a", 1, 3600);
    let original_summary = format!("Original completion note {}", "S".repeat(50_000));
    let item1 = store.get_work_item(work_id).unwrap();
    let ev = store
        .record_work_evidence(
            &RecordWorkEvidenceRequest {
                work_id,
                run_id: held.run_id,
                expected_work_revision: item1.revision,
                holder: held.holder.clone(),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: original_summary.clone(),
                refs: Vec::new(),
                actor: actor("worker/s"),
                idempotency_key: "sup-ev-a".into(),
                recorded_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item2 = store.get_work_item(work_id).unwrap();
    store
        .checkpoint_work(
            &CheckpointWorkRequest {
                work_id,
                run_id: held.run_id,
                expected_work_revision: item2.revision,
                holder: held.holder.clone(),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: original_summary.clone(),
                evidence: Some(vec![ev.clone()]),
                actor: actor("worker/s"),
                idempotency_key: "sup-cp-a".into(),
                checkpointed_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let item3 = store.get_work_item(work_id).unwrap();
    crate::storage::work::test_support::complete(
        &mut store,
        &item3,
        &held,
        "worker/s",
        &ev,
        "sup-done-a",
        4,
    )
    .unwrap();

    let notes_profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("box-s".into()),
    };
    let mut exported = store
        .export_task_tree_with_options(&project_a, &notes_profile.options())
        .unwrap()
        .tree;
    assert_eq!(exported.tasks[0].notes.len(), 1);
    assert_eq!(exported.tasks[0].notes[0].body, original_summary);
    // Admit a peer completion-text correction that still carries the 50 KiB note in baseline.
    exported.tasks[0].completion.as_mut().unwrap().summary = "Corrected completion summary".into();
    apply_tree(
        &mut store,
        &project_a,
        &exported,
        true,
        Some("box-s"),
        "sup-corr-a",
        5,
    )
    .unwrap();
    let head = FolderHead {
        project_id: project_a.clone(),
        profile: notes_profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(
            &store.connection,
            &project_a,
        )
        .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Reopen the task; actual export drops the superseded 50 KiB note!
    let item4 = store.get_work_item(work_id).unwrap();
    store
        .reopen_work(
            &ReopenWorkRequest {
                work_id,
                expected_work_revision: item4.revision,
                reason: "follow-up".into(),
                actor: actor("architect/s"),
                idempotency_key: "sup-reopen-a".into(),
                reopened_at: at(6),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let after_reopen = store
        .export_task_tree_with_options(&project_a, &notes_profile.options())
        .unwrap();
    assert!(
        after_reopen.tree.tasks[0].notes.is_empty(),
        "actual export must drop superseded completion note after reopen"
    );

    // Fill decisions up to within ~20 KiB of 1 MiB (fits ONLY because the 50 KiB superseded
    // note is NOT charged by `capture_for_budget`!).
    let chunk = "d".repeat(60_000);
    for idx in 0..17usize {
        record_decision(
            &mut store,
            &project_a,
            work_id,
            &chunk,
            "architect/s",
            &format!("sup-fill-{idx}"),
            10 + idx as i64,
        );
    }
    let final_export = store
        .export_task_tree_with_options(&project_a, &notes_profile.options())
        .unwrap();
    assert!(final_export.tree.tasks[0].notes.is_empty());
    let final_bytes = crate::task_sync::pretty(&final_export.tree.tasks[0])
        .unwrap()
        .len();
    assert!(
        final_bytes <= limit && final_bytes + 50_000 > limit,
        "final export must fit <= {limit} only because 50 KiB superseded note was omitted, got {final_bytes}"
    );

    // Part B: Prospective import carrying a completion-text correction (while incoming.notes
    // still carries the 50 KiB superseded note) + decisions totaling ~1020 KiB MUST apply!
    let project_b = ProjectId("budget-superseded-note-import".into());
    let mut store_b = SqliteStore::open_in_memory().unwrap();
    let created_b = create_open(&mut store_b, &project_b, "Superseded note import budget");
    let work_b = created_b.work_id;
    let held_b = claim(&mut store_b, &created_b, "worker/b", "sup-claim-b", 1, 3600);
    let ib1 = store_b.get_work_item(work_b).unwrap();
    let ev_b = store_b
        .record_work_evidence(
            &RecordWorkEvidenceRequest {
                work_id: work_b,
                run_id: held_b.run_id,
                expected_work_revision: ib1.revision,
                holder: held_b.holder.clone(),
                claim_id: held_b.claim_id,
                claim_fence: held_b.fence,
                summary: original_summary.clone(),
                refs: Vec::new(),
                actor: actor("worker/b"),
                idempotency_key: "sup-ev-b".into(),
                recorded_at: at(2),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let ib2 = store_b.get_work_item(work_b).unwrap();
    store_b
        .checkpoint_work(
            &CheckpointWorkRequest {
                work_id: work_b,
                run_id: held_b.run_id,
                expected_work_revision: ib2.revision,
                holder: held_b.holder.clone(),
                claim_id: held_b.claim_id,
                claim_fence: held_b.fence,
                summary: original_summary,
                evidence: Some(vec![ev_b.clone()]),
                actor: actor("worker/b"),
                idempotency_key: "sup-cp-b".into(),
                checkpointed_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let ib3 = store_b.get_work_item(work_b).unwrap();
    crate::storage::work::test_support::complete(
        &mut store_b,
        &ib3,
        &held_b,
        "worker/b",
        &ev_b,
        "sup-done-b",
        4,
    )
    .unwrap();
    let mut incoming_b = store_b
        .export_task_tree_with_options(&project_b, &notes_profile.options())
        .unwrap()
        .tree;
    assert_eq!(incoming_b.tasks[0].notes.len(), 1);
    apply_tree(
        &mut store_b,
        &project_b,
        &incoming_b,
        true,
        Some("box-s"),
        "sup-base-b",
        5,
    )
    .unwrap();
    // Peer sends a prospective completion correction while still carrying the 50 KiB note
    // AND 17 x 60 KiB decisions (fits <= 1 MiB once the prospective correction drops the note).
    incoming_b.tasks[0].completion.as_mut().unwrap().summary =
        "Prospective corrected completion".into();
    for idx in 0..17usize {
        let id_hex = format!("{:064x}", idx + 1);
        incoming_b.tasks[0]
            .decisions
            .push(crate::task_sync::notes::SharedDecision {
                id: crate::ObjectId::from_stored(id_hex).unwrap(),
                body: chunk.clone(),
                author: crate::task_sync::SharedActor {
                    actor_id: "architect/b".into(),
                    actor_kind: "agent".into(),
                },
                recorded_at: at(10 + idx as i64),
            });
    }
    incoming_b.tasks[0]
        .decisions
        .sort_by(|a, b| a.id.cmp(&b.id));
    let res_b = apply_tree(
        &mut store_b,
        &project_b,
        &incoming_b,
        true,
        Some("box-s"),
        "sup-import-b",
        30,
    )
    .unwrap();
    assert_eq!(
        res_b.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Applied,
        "incoming prospective completion correction dropping 50 KiB note must apply cleanly: {:?}",
        res_b.tasks[0]
    );
    let post_b = store_b
        .export_task_tree_with_options(&project_b, &notes_profile.options())
        .unwrap();
    assert!(post_b.tree.tasks[0].notes.is_empty());
    let post_b_bytes = crate::task_sync::pretty(&post_b.tree.tasks[0])
        .unwrap()
        .len();
    assert!(post_b_bytes <= limit && post_b_bytes + 50_000 > limit);
}

#[test]
fn open_task_decision_budget_reserves_only_current_episode_not_earlier_recovered_started() {
    use crate::domain::RecordWorkPlanningDecisionRequest;
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let project = ProjectId("open-budget-recovered-started-exact".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let created = create_open(&mut store, &project, "Open recovered started exact budget");
    let work_id = created.work_id;

    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-o".into()),
    };
    let head = FolderHead {
        project_id: project.clone(),
        profile: profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 1,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 1,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::new(),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    let tx = store.begin_work_mutation().unwrap();
    crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Claim 1 (expired at 63s) recovered by Claim 2 (active current episode on open task).
    let i1 = store.get_work_item(work_id).unwrap();
    store
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id,
                expected_run_id: i1.active_run_id,
                expected_work_revision: i1.revision,
                holder: SessionId("worker/old".into()),
                ttl_seconds: 60,
                actor: actor("worker/old"),
                idempotency_key: "open-rec-1".into(),
                claimed_at: at(3),
                recovery_reason: None,
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let i2 = store.get_work_item(work_id).unwrap();
    let claim2 = store
        .claim_work(
            &crate::domain::ClaimWorkRequest {
                work_id,
                expected_run_id: i2.active_run_id,
                expected_work_revision: i2.revision,
                holder: SessionId("worker/cur".into()),
                ttl_seconds: 3600,
                actor: actor("worker/cur"),
                idempotency_key: "open-rec-2".into(),
                claimed_at: at(70),
                recovery_reason: Some("recover expired claim".into()),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // Fill 17 x 60 KiB decisions.
    let chunk = "r".repeat(60_000);
    for idx in 0..17usize {
        record_decision(
            &mut store,
            &project,
            work_id,
            &chunk,
            "architect/o",
            &format!("open-rec-fill-{idx}"),
            80 + idx as i64,
        );
    }

    // Measure exact overhead of one more decision when BOTH episodes are `Started`.
    let mut probe = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap()
        .tree
        .tasks[0]
        .clone();
    assert_eq!(probe.activity["box-o"].len(), 2);
    probe
        .decisions
        .push(crate::task_sync::notes::SharedDecision {
            id: ObjectId::mint(),
            body: String::new(),
            author: SharedActor::from_actor(&actor("architect/o")),
            recorded_at: at(120),
        });
    let base_both_started = crate::task_sync::pretty(&probe).unwrap().len();
    // Exact body size where reserving ONLY the current episode (+2 bytes for Started->Abandoned
    // rev=2, NOT +4 for both episodes and NOT +1 extra digit for rev=10) fits at EXACTLY `limit`!
    let exact_body_len = limit - base_both_started - 2;
    assert!(exact_body_len > 100 && exact_body_len < 65_536);

    // 1. One byte over MUST refuse.
    let latest = store.get_work_item(work_id).unwrap();
    let over_err = store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: latest.revision,
                session_id: SessionId("architect/o".into()),
                body: "x".repeat(exact_body_len + 1),
                actor: actor("architect/o"),
                idempotency_key: "open-rec-over".into(),
                recorded_at: at(120),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(
        over_err
            .to_string()
            .contains("exceed the 1048576 byte sync limit"),
        "{over_err}"
    );

    // 2. Exact fit (`exact_body_len`) MUST succeed (only current episode reserved, rev 2)!
    store
        .record_work_planning_decision(
            &RecordWorkPlanningDecisionRequest {
                project_id: project.clone(),
                work_id,
                expected_work_revision: latest.revision,
                session_id: SessionId("architect/o".into()),
                body: "x".repeat(exact_body_len),
                actor: actor("architect/o"),
                idempotency_key: "open-rec-exact".into(),
                recorded_at: at(120),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();

    // 3. Releasing the current claim keeps the exported file <= `limit` (<= 1 MiB)!
    let after_dec = store.get_work_item(work_id).unwrap();
    store
        .release_work(
            &crate::domain::ReleaseWorkRequest {
                work_id,
                run_id: claim2.run_id,
                expected_work_revision: after_dec.revision,
                holder: claim2.holder,
                claim_id: claim2.claim_id,
                claim_fence: claim2.fence,
                reason: "done".into(),
                waiver_reason: Some("no work started".into()),
                actor: actor("worker/cur"),
                idempotency_key: "open-rec-rel".into(),
                released_at: at(121),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap();
    let exported_bytes = crate::task_sync::pretty(&exported.tree.tasks[0])
        .unwrap()
        .len();
    assert!(
        exported_bytes <= limit,
        "after releasing current claim, exported bytes ({exported_bytes}) must remain <= {limit}"
    );
}

#[test]
fn default_freshness_refusal_emits_metadata_only_for_multiple_decision_overlaps_without_charging_budget()
 {
    use crate::storage::{
        FolderDisk, FolderHead, FolderHeadReason, FolderSource,
        work::task_sync::folder_import::{
            COMPARISON_BUDGET_CHARGES, FolderDeltaApply, FolderDeltaBasis, PendingSelections,
        },
    };

    let project = ProjectId("freshness-metadata-only-multi".into());
    let mut store = SqliteStore::open_in_memory().unwrap();
    let t1 = create_open(&mut store, &project, "Base title 1").work_id;
    let t2 = create_open(&mut store, &project, "Base title 2").work_id;
    let sentinel1 = "FRESHNESS_DECISION_BODY_ONE_NEVER_INLINE";
    let sentinel2 = "FRESHNESS_DECISION_BODY_TWO_NEVER_INLINE";
    record_decision(&mut store, &project, t1, sentinel1, "arch/f", "fd-1", 1);
    record_decision(&mut store, &project, t2, sentinel2, "arch/f", "fd-2", 2);

    let profile = ExportProfile {
        include_notes: false,
        origin_machine: Some("box-f".into()),
    };
    let exported = store
        .export_task_tree_with_options(&project, &profile.options())
        .unwrap();
    apply_tree(
        &mut store,
        &project,
        &exported.tree,
        false,
        Some("box-f"),
        "fresh-base",
        3,
    )
    .unwrap();
    let mut head = FolderHead {
        project_id: project.clone(),
        profile: profile.clone(),
        previous: None,
        reason: FolderHeadReason::Bootstrap,
        cut: crate::storage::work::task_sync::producing_origin::cut_on(&store.connection, &project)
            .unwrap(),
        decision_position: None,
        inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
        task_count: 2,
        task_bytes: 0,
        source: Some(FolderSource {
            commit: "a".repeat(40),
            inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
            task_count: 2,
            task_bytes: 0,
        }),
        disk: FolderDisk::Committed {
            commit: "a".repeat(40),
        },
        pending: std::collections::BTreeMap::new(),
        unexported: std::collections::BTreeSet::from([t1, t2]),
        exported: std::collections::BTreeMap::new(),
        rewritten: false,
    };
    head.unexported.insert(t1);
    head.unexported.insert(t2);
    let tx = store.begin_work_mutation().unwrap();
    let head_id = crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
    tx.commit().unwrap();

    // Competing local and incoming planning edits on BOTH unexported tasks.
    for (idx, tid) in [t1, t2].into_iter().enumerate() {
        let item = store.get_work_item(tid).unwrap();
        store
            .revise_work(
                &crate::domain::ReviseWorkRequest {
                    work_id: tid,
                    expected_revision: item.revision,
                    authority: crate::domain::WorkPlanningAuthority::Project,
                    patch: crate::domain::WorkRevisionPatch {
                        title: Some(format!("Local competing {idx}")),
                        ..Default::default()
                    },
                    actor: actor("arch/f"),
                    idempotency_key: format!("fresh-local-{idx}"),
                    updated_at: at(4 + idx as i64),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    let mut changes = std::collections::BTreeMap::new();
    for (idx, doc) in exported.tree.tasks.iter().enumerate() {
        let mut incoming_doc = doc.clone();
        incoming_doc.title = format!("Remote competing {idx}");
        changes.insert(doc.id, Some(incoming_doc));
    }
    let empty_shared = std::collections::BTreeMap::new();
    let empty_discarded = std::collections::BTreeSet::new();
    let empty_written = std::collections::BTreeMap::new();
    let empty_memories = std::collections::BTreeMap::new();
    let empty_mem_opts = std::collections::BTreeMap::new();

    COMPARISON_BUDGET_CHARGES.with(|c| c.set(0));
    crate::task_sync::shared::GOVERNING_EQUAL_CALLS.with(|c| c.set(0));
    let err = store
        .apply_task_sync_folder_delta_with_confirmation(
            &FolderDeltaApply {
                project: &project,
                actor: &actor("sync/f"),
                profile: &profile,
                head: &head_id,
                incoming: FolderSource {
                    commit: "b".repeat(40),
                    inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                    task_count: 2,
                    task_bytes: 0,
                },
                changes: &changes,
                shared: &empty_shared,
                discarded: &empty_discarded,
                written: &empty_written,
                memories: &empty_memories,
                memory_options: &empty_mem_opts,
                dry_run: true,
                now: at(10),
            },
            None,
            FolderDeltaBasis::Caller,
            false,
            None,
            &std::collections::BTreeMap::new(),
            None,
            &std::collections::BTreeMap::new(),
            &PendingSelections::default(),
            |_| Ok::<(), StoreError>(()),
        )
        .unwrap_err();
    assert_eq!(
        COMPARISON_BUDGET_CHARGES.with(std::cell::Cell::get),
        0,
        "default freshness refusal without --comparison-dir must not charge ComparisonBudget"
    );
    assert_eq!(
        crate::task_sync::shared::GOVERNING_EQUAL_CALLS.with(std::cell::Cell::get),
        6,
        "freshness refusal with 2 overlapping tasks must compare each pair once (3 per task, not 5)"
    );
    let msg = err.to_string();
    assert!(
        msg.contains(&t1.0.to_string())
            && msg.contains(&t2.0.to_string())
            && msg.contains("metadata_only"),
        "expected both overlapping task IDs with metadata_only: {msg}"
    );
    assert!(
        !msg.contains(sentinel1) && !msg.contains(sentinel2) && !msg.contains("Local competing"),
        "freshness refusal must never leak decision or title prose: {msg}"
    );

    // Direct reference-only governing_equal sanity: inert members ignored, governing field detected.
    let mut doc_a = exported.tree.tasks[0].clone();
    let mut doc_b = doc_a.clone();
    doc_b.decisions.clear();
    assert!(crate::task_sync::shared::governing_equal(&doc_a, &doc_b));
    doc_a.title = "Different title".into();
    assert!(!crate::task_sync::shared::governing_equal(&doc_a, &doc_b));
}

#[test]
fn notes_on_decision_budget_caches_completion_supersession_per_episode_for_multi_note_checkpoints()
{
    use crate::domain::{CheckpointWorkRequest, RecordWorkEvidenceRequest, ReopenWorkRequest};
    use crate::storage::work::task_sync::shared::SUPERSESSION_EPISODE_LOADS;
    use crate::storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource};

    let notes_profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("box-c".into()),
    };
    let setup_multi_note_completion =
        |project_name: &str, apply_correction: bool| -> (SqliteStore, ProjectId, WorkId) {
            let project = ProjectId(project_name.into());
            let mut store = SqliteStore::open_in_memory().unwrap();
            let created = create_open(&mut store, &project, "Multi-note checkpoint task");
            let work_id = created.work_id;
            let held = claim(&mut store, &created, "worker/c", "mc-claim", 1, 3600);
            let original_summary = "Original checkpoint summary".to_string();
            let mut ev_ids = Vec::new();
            for idx in 0..6usize {
                let cur = store.get_work_item(work_id).unwrap();
                let ev_id = store
                    .record_work_evidence(
                        &RecordWorkEvidenceRequest {
                            work_id,
                            run_id: held.run_id,
                            expected_work_revision: cur.revision,
                            holder: held.holder.clone(),
                            claim_id: held.claim_id,
                            claim_fence: held.fence,
                            summary: if idx == 0 {
                                original_summary.clone()
                            } else {
                                format!("Additional run note {idx}")
                            },
                            refs: Vec::new(),
                            actor: actor("worker/c"),
                            idempotency_key: format!("mc-ev-{idx}"),
                            recorded_at: at(2 + idx as i64),
                        },
                        &crate::DevelopmentNoopRedactor,
                    )
                    .unwrap();
                ev_ids.push(ev_id);
            }
            let cur = store.get_work_item(work_id).unwrap();
            store
                .checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id,
                        run_id: held.run_id,
                        expected_work_revision: cur.revision,
                        holder: held.holder.clone(),
                        claim_id: held.claim_id,
                        claim_fence: held.fence,
                        summary: original_summary,
                        evidence: Some(ev_ids.clone()),
                        actor: actor("worker/c"),
                        idempotency_key: "mc-cp".into(),
                        checkpointed_at: at(10),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let cur = store.get_work_item(work_id).unwrap();
            crate::storage::work::test_support::complete(
                &mut store, &cur, &held, "worker/c", &ev_ids[0], "mc-done", 11,
            )
            .unwrap();
            let mut tree = store
                .export_task_tree_with_options(
                    &project,
                    &ExportProfile {
                        include_notes: false,
                        origin_machine: Some("box-c".into()),
                    }
                    .options(),
                )
                .unwrap()
                .tree;
            if apply_correction {
                tree.tasks[0].completion.as_mut().unwrap().summary =
                    "Corrected completion summary".into();
            }
            apply_tree(
                &mut store,
                &project,
                &tree,
                false,
                Some("box-c"),
                "mc-base",
                12,
            )
            .unwrap();
            let cur = store.get_work_item(work_id).unwrap();
            store
                .reopen_work(
                    &ReopenWorkRequest {
                        work_id,
                        expected_work_revision: cur.revision,
                        reason: "follow-up".into(),
                        actor: actor("worker/c"),
                        idempotency_key: "mc-reopen".into(),
                        reopened_at: at(13),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
            let head = FolderHead {
                project_id: project.clone(),
                profile: notes_profile.clone(),
                previous: None,
                reason: FolderHeadReason::Bootstrap,
                cut: crate::storage::work::task_sync::producing_origin::cut_on(
                    &store.connection,
                    &project,
                )
                .unwrap(),
                decision_position: None,
                inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                task_count: 1,
                task_bytes: 0,
                source: Some(FolderSource {
                    commit: "c".repeat(40),
                    inventory_root: crate::task_sync::inventory::InventoryRoot::ZERO,
                    task_count: 1,
                    task_bytes: 0,
                }),
                disk: FolderDisk::Committed {
                    commit: "c".repeat(40),
                },
                pending: std::collections::BTreeMap::new(),
                unexported: std::collections::BTreeSet::new(),
                exported: std::collections::BTreeMap::new(),
                rewritten: false,
            };
            let tx = store.begin_work_mutation().unwrap();
            crate::storage::work::task_sync::folder_head::append_on(&tx, &head).unwrap();
            tx.commit().unwrap();
            (store, project, work_id)
        };

    // Case 1: Positive supersession across 6 native checkpoint evidence notes loads the episode ONCE.
    let (mut store_pos, project_pos, work_pos) =
        setup_multi_note_completion("cache-superseded-pos", true);
    SUPERSESSION_EPISODE_LOADS.with(|c| c.set(0));
    record_decision(
        &mut store_pos,
        &project_pos,
        work_pos,
        "Decision after corrected completion",
        "arch/c",
        "mc-dec-pos",
        20,
    );
    assert_eq!(
        SUPERSESSION_EPISODE_LOADS.with(std::cell::Cell::get),
        1,
        "positive completion supersession across 6 checkpoint notes must load the episode once"
    );

    // Case 2: Negative supersession across 6 native checkpoint evidence notes also loads ONCE.
    let (mut store_neg, project_neg, work_neg) =
        setup_multi_note_completion("cache-superseded-neg", false);
    SUPERSESSION_EPISODE_LOADS.with(|c| c.set(0));
    record_decision(
        &mut store_neg,
        &project_neg,
        work_neg,
        "Decision after uncorrected completion",
        "arch/c",
        "mc-dec-neg",
        20,
    );
    assert_eq!(
        SUPERSESSION_EPISODE_LOADS.with(std::cell::Cell::get),
        1,
        "negative completion supersession across 6 checkpoint notes must load the episode once"
    );

    // Case 3: N separate corrected completion/reopen episodes with 1 eligible note each
    // must check membership strictly linearly (N checks, not N^2) on batched notes-on export.
    let project_lin = ProjectId("cache-superseded-linear-episodes".into());
    let mut store_lin = SqliteStore::open_in_memory().unwrap();
    let created_lin = create_open(&mut store_lin, &project_lin, "Multi-episode linear check");
    let work_lin = created_lin.work_id;
    let cycles = 4usize;
    for cycle in 0..cycles {
        let base_t = 100 + (cycle as i64) * 10;
        let cur = store_lin.get_work_item(work_lin).unwrap();
        let held = claim(
            &mut store_lin,
            &cur,
            "worker/l",
            &format!("lin-claim-{cycle}"),
            base_t,
            3600,
        );
        let cur = store_lin.get_work_item(work_lin).unwrap();
        let summary = format!("Cycle {cycle} original completion");
        let ev_id = store_lin
            .record_work_evidence(
                &RecordWorkEvidenceRequest {
                    work_id: work_lin,
                    run_id: held.run_id,
                    expected_work_revision: cur.revision,
                    holder: held.holder.clone(),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary: summary.clone(),
                    refs: Vec::new(),
                    actor: actor("worker/l"),
                    idempotency_key: format!("lin-ev-{cycle}"),
                    recorded_at: at(base_t + 1),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cur = store_lin.get_work_item(work_lin).unwrap();
        store_lin
            .checkpoint_work(
                &CheckpointWorkRequest {
                    work_id: work_lin,
                    run_id: held.run_id,
                    expected_work_revision: cur.revision,
                    holder: held.holder.clone(),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary,
                    evidence: Some(vec![ev_id.clone()]),
                    actor: actor("worker/l"),
                    idempotency_key: format!("lin-cp-{cycle}"),
                    checkpointed_at: at(base_t + 2),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let cur = store_lin.get_work_item(work_lin).unwrap();
        crate::storage::work::test_support::complete(
            &mut store_lin,
            &cur,
            &held,
            "worker/l",
            &ev_id,
            &format!("lin-done-{cycle}"),
            base_t + 3,
        )
        .unwrap();
        let mut tree = store_lin
            .export_task_tree_with_options(
                &project_lin,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: Some("box-c".into()),
                }
                .options(),
            )
            .unwrap()
            .tree;
        tree.tasks[0].completion.as_mut().unwrap().summary =
            format!("Cycle {cycle} corrected completion");
        apply_tree(
            &mut store_lin,
            &project_lin,
            &tree,
            false,
            Some("box-c"),
            &format!("lin-corr-{cycle}"),
            base_t + 4,
        )
        .unwrap();
        let cur = store_lin.get_work_item(work_lin).unwrap();
        store_lin
            .reopen_work(
                &ReopenWorkRequest {
                    work_id: work_lin,
                    expected_work_revision: cur.revision,
                    reason: format!("reopen cycle {cycle}"),
                    actor: actor("worker/l"),
                    idempotency_key: format!("lin-reopen-{cycle}"),
                    reopened_at: at(base_t + 5),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    SUPERSESSION_EPISODE_LOADS.with(|c| c.set(0));
    crate::storage::work::task_sync::shared::SUPERSESSION_MEMBERSHIP_CHECKS.with(|c| c.set(0));
    let lin_export = store_lin
        .export_task_tree_with_options(&project_lin, &notes_profile.options())
        .unwrap();
    assert!(
        lin_export.tree.tasks[0].notes.is_empty(),
        "all 4 superseded cycle notes must be omitted"
    );
    assert_eq!(
        SUPERSESSION_EPISODE_LOADS.with(std::cell::Cell::get),
        cycles,
        "4 distinct corrected completion episodes must load once each"
    );
    assert_eq!(
        crate::storage::work::task_sync::shared::SUPERSESSION_MEMBERSHIP_CHECKS
            .with(std::cell::Cell::get),
        cycles,
        "batched supersession across 4 episodes with 1 note each must perform 4 membership checks, not 4*4=16"
    );
}

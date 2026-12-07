use super::*;

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let mut command = crate::task_sync::git::command(root, args);
    command
        .env("GIT_AUTHOR_NAME", "Publication fixture")
        .env("GIT_AUTHOR_EMAIL", "publication@example.invalid")
        .env("GIT_COMMITTER_NAME", "Publication fixture")
        .env("GIT_COMMITTER_EMAIL", "publication@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("absent-global-config"));
    let _no_wall_clock_deadlines =
        crate::task_sync::exchange::test_support::DisableWallClockDeadlines::enter();
    let bytes = crate::task_sync::git::run_query_command(
        command,
        args[0],
        false,
        None,
        crate::operation_time::MINIMUM,
        crate::task_sync::git::QueryStderrPolicy::ErrorOnly,
    )
    .unwrap();
    String::from_utf8(bytes).unwrap().trim().into()
}

#[test]
fn shared_updates_full_folder_publication_keeps_ordinary_reads_offline_and_caches_git_by_commit() {
    // The export reads the confirmed publication once and shares it across
    // every member it needs, so its Git processes do not grow with them.
    assert_eq!(
        publication_export_launches(2, false),
        publication_export_launches(200, false)
    );
}

/// Git processes the export of `count` items from one confirmed full-folder
/// publication starts, after checking it keys them by commit and that
/// ordinary reads stay offline.
#[allow(
    clippy::too_many_lines,
    reason = "one publication workflow checks keyed capture and subsequent offline reads"
)]
fn publication_export_launches(count: usize, support_case: bool) -> usize {
    let home = crate::test_support::temp_home().unwrap();
    let mut store = SqliteStore::open(home.path().join("work.db")).unwrap();
    let mut binding = binding(home.path());
    binding.profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    std::fs::create_dir_all(&binding.repository.main_checkout).unwrap();
    git(&binding.repository.main_checkout, &["init", "--quiet"]);
    let binding_id = store.activate_task_sync_binding(&binding).unwrap();
    let mut items = Vec::new();
    for index in 0..count {
        let mut request = crate::storage::work::test_support::root_request(
            &binding.project.0,
            &format!("native-{index}"),
            0,
        );
        request.notes = vec![format!("Native prose {index}")];
        items.push(
            store
                .create_work(&request, &crate::DevelopmentNoopRedactor)
                .unwrap(),
        );
    }
    let exported = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap();
    crate::task_sync::directory::write_folder(
        &binding.repository.main_checkout.join(".engram"),
        &exported.tree,
        &binding.profile,
    )
    .unwrap();
    git(&binding.repository.main_checkout, &["add", "--", ".engram"]);
    git(
        &binding.repository.main_checkout,
        &["commit", "--quiet", "-m", "Publish task fixture"],
    );
    let oid = git(&binding.repository.main_checkout, &["rev-parse", "HEAD"]);
    let snapshot = crate::task_sync::git::read_task_snapshot(
        &binding.repository.git_directory,
        &binding.project,
        &oid,
    )
    .unwrap();
    let mut selected =
        super::super::super::tests::input(&store, &binding_id, &binding, exported.tree.clone());
    selected.intent.direction = Direction::Outgoing;
    selected.intent.local_planning_basis = selected.intent.candidate.planning_fingerprint.clone();
    selected.intent.commit.oid = snapshot.commit.oid;
    selected.intent.commit.tree = snapshot.commit.tree;
    selected.intent.commit.parents = snapshot.commit.parents;
    selected.intent.commit.raw_bytes_fingerprint = snapshot.commit.raw_bytes_fingerprint;
    std::fs::write(
        binding
            .repository
            .git_directory
            .join("engram-task-sync-commits")
            .join(format!("{}.json", selected.intent.operation)),
        crate::canonical::canonical_bytes(&selected.intent.commit).unwrap(),
    )
    .unwrap();
    store.prepare_task_sync_exchange(&selected, at(6)).unwrap();
    store
        .record_task_sync_exchange_progress(&selected, OutgoingProgress::LocalCommitRecorded, at(7))
        .unwrap();
    store
        .record_task_sync_exchange_progress(&selected, OutgoingProgress::PushStarted, at(8))
        .unwrap();
    store
        .record_task_sync_exchange_progress(
            &selected,
            OutgoingProgress::Observed(PublicationObservation::Confirmed {
                observed_tip: oid.clone(),
            }),
            at(9),
        )
        .unwrap();

    crate::storage::work::task_sync::origin::PUBLICATION_SNAPSHOT_READS.with(|count| count.set(0));
    let launches = std::rc::Rc::new(std::cell::Cell::new(0));
    let observed = std::rc::Rc::clone(&launches);
    let previous = crate::task_sync::git::BEFORE_QUERY
        .with(|hook| hook.replace(Some(Box::new(move |_| observed.set(observed.get() + 1)))));
    let reexported = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap();
    crate::task_sync::git::BEFORE_QUERY.with(|hook| hook.replace(previous));
    assert_eq!(reexported.tree, exported.tree);
    crate::storage::work::task_sync::origin::PUBLICATION_SNAPSHOT_READS
        .with(|count| assert_eq!(count.get(), 1));
    assert!(store.verify_all().unwrap().is_healthy());
    if support_case {
        let target = store.get_work_item(items[0].work_id).unwrap();
        let claim = crate::storage::work::test_support::claim(
            &mut store,
            &target,
            "executor",
            "support-claim",
            10,
            60,
        );
        let item = store.get_work_item(target.work_id).unwrap();
        let extra = store
            .record_work_observation(
                &crate::domain::RecordWorkObservationRequest {
                    status: false,
                    project_id: binding.project.clone(),
                    work_id: item.work_id,
                    expected_work_revision: item.revision,
                    session_id: crate::SessionId("observer".into()),
                    summary: "Unpublished support note".into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(actor("observer")),
                    idempotency_key: "support-local-note".into(),
                    recorded_at: at(11),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .evidence;
        let mut incoming = exported.tree.clone();
        let held = incoming
            .tasks
            .iter_mut()
            .find(|task| task.id == item.work_id)
            .unwrap();
        held.title = "Held peer edit".into();
        let mut added = held.clone();
        added.id = crate::WorkId(uuid::Uuid::new_v4());
        added.title = "New dependent task".into();
        added.notes.clear();
        added.activity.clear();
        added.prerequisites = vec![item.work_id];
        incoming.tasks.push(added.clone());
        incoming.tasks.sort_by_key(|task| task.id.0);
        let basis = store
            .export_task_sync_folder(&binding.project, &binding.profile)
            .unwrap()
            .export_basis;
        let result = store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &binding.project,
                    actor: &actor("receiver"),
                    tree: &incoming,
                    export_basis: &basis,
                    profile: &binding.profile,
                    complete: true,
                    now: at(12),
                },
                "support-published-import",
            )
            .unwrap();
        assert!(
            result.tasks.iter().any(|task| task.task == item.work_id
                && task.status == crate::storage::TaskSyncTaskStatus::Held),
            "{result:?}"
        );
        assert!(
            result.tasks.iter().any(|task| task.task == added.id
                && task.status == crate::storage::TaskSyncTaskStatus::Applied),
            "{result:?}"
        );
        let baseline = crate::storage::work::task_sync::baseline::entries(
            &store.connection,
            &binding.project,
            [item.work_id],
        )
        .unwrap();
        let document = baseline[&item.work_id].document.as_ref().unwrap();
        let published_note = &exported
            .tree
            .tasks
            .iter()
            .find(|task| task.id == item.work_id)
            .unwrap()
            .notes[0];
        assert!(
            document
                .notes
                .iter()
                .any(|note| note.id == published_note.id)
        );
        assert!(!document.notes.iter().any(|note| note.id == extra));
        let item = store.get_work_item(item.work_id).unwrap();
        store
            .release_work(
                &crate::ReleaseWorkRequest {
                    work_id: item.work_id,
                    run_id: claim.run_id,
                    claim_id: claim.claim_id,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId("executor".into()),
                    claim_fence: claim.fence,
                    waiver_reason: Some("No contribution yet".into()),
                    actor: actor("executor"),
                    reason: "Apply peer change".into(),
                    idempotency_key: "support-release".into(),
                    released_at: at(13),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        incoming
            .tasks
            .iter_mut()
            .find(|task| task.id == item.work_id)
            .unwrap()
            .notes
            .retain(|note| note.id != published_note.id);
        let basis = store
            .export_task_sync_folder(&binding.project, &binding.profile)
            .unwrap()
            .export_basis;
        let result = store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &binding.project,
                    actor: &actor("receiver"),
                    tree: &incoming,
                    export_basis: &basis,
                    profile: &binding.profile,
                    complete: true,
                    now: at(14),
                },
                "support-published-removal",
            )
            .unwrap();
        assert!(
            result.tasks.iter().any(|task| task.task == item.work_id
                && task.status == crate::storage::TaskSyncTaskStatus::Applied),
            "{result:?}"
        );
        let final_tree = store
            .export_task_sync_folder(&binding.project, &binding.profile)
            .unwrap()
            .tree;
        let final_task = final_tree
            .tasks
            .iter()
            .find(|task| task.id == item.work_id)
            .unwrap();
        assert!(
            !final_task
                .notes
                .iter()
                .any(|note| note.id == published_note.id)
        );
        assert!(final_task.notes.iter().any(|note| note.id == extra));
        return launches.get();
    }
    std::fs::rename(
        &binding.repository.git_directory,
        home.path().join("offline-git"),
    )
    .unwrap();
    crate::storage::work::task_sync::origin::PUBLICATION_SNAPSHOT_READS.with(|count| count.set(0));
    for item in &items {
        let notes = store
            .work_record_index(
                &binding.project,
                item.work_id,
                crate::storage::WorkRecordKind::Notes,
            )
            .unwrap();
        assert_eq!(notes.len(), 1);
        let crate::storage::WorkRecordContent::Note(note) = store
            .work_record_content(&binding.project, item.work_id, &notes[0])
            .unwrap()
        else {
            panic!("native note expected");
        };
        assert!(note.summary.starts_with("Native prose"));
    }
    store
        .save_work_graph_snapshot(
            &binding.project,
            &actor("reader"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(10),
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    crate::storage::work::task_sync::origin::PUBLICATION_SNAPSHOT_READS
        .with(|count| assert_eq!(count.get(), 0));
    let error = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap_err();
    assert_eq!(
        crate::store_error_value(&error)["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    assert!(error.to_string().contains(&oid));
    launches.get()
}

#[test]
fn confirmed_publication_support_keeps_shared_but_not_unpublished_notes() {
    publication_export_launches(1, true);
}

#[test]
fn claimed_published_task_with_withdrawn_foreign_note_and_no_native_notes_exports_cleanly() {
    let home = crate::test_support::temp_home().unwrap();
    let mut store = SqliteStore::open(home.path().join("work.db")).unwrap();
    let mut binding = binding(home.path());
    binding.profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    std::fs::create_dir_all(&binding.repository.main_checkout).unwrap();
    git(&binding.repository.main_checkout, &["init", "--quiet"]);
    let binding_id = store.activate_task_sync_binding(&binding).unwrap();

    // Host B creates a task with a foreign shared note N.
    let mut peer_b = SqliteStore::open_in_memory().unwrap();
    let mut req_b = crate::storage::work::test_support::root_request(
        &binding.project.0,
        "foreign-note-task",
        0,
    );
    req_b.notes = vec!["Foreign shared note from host B".into()];
    let item_b = peer_b
        .create_work(&req_b, &crate::DevelopmentNoopRedactor)
        .unwrap();
    let profile_b = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-b".into()),
    };
    let exported_b = peer_b
        .export_task_sync_folder(&binding.project, &profile_b)
        .unwrap();
    assert_eq!(exported_b.tree.tasks[0].notes.len(), 1);

    // Host A imports task T with foreign note N (zero native notes on host A),
    // claims T (creating a Claimed event so retained_for_capture_with_notes consults
    // confirmed publications), and confirms a Git publication carrying N.
    let empty_a = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap();
    store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &binding.project,
                actor: &actor("importer-a"),
                tree: &exported_b.tree,
                export_basis: &empty_a.export_basis,
                profile: &binding.profile,
                complete: true,
                now: at(2),
            },
            "foreign-import-a",
        )
        .unwrap();
    let item_a = store.get_work_item(item_b.work_id).unwrap();
    let _claim = store
        .claim_work(
            &crate::ClaimWorkRequest {
                work_id: item_a.work_id,
                expected_work_revision: item_a.revision,
                expected_run_id: None,
                holder: crate::SessionId("runner-a".into()),
                ttl_seconds: 300,
                recovery_reason: None,
                actor: actor("runner-a"),
                idempotency_key: "foreign-claim-a".into(),
                claimed_at: at(3),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
    let published = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap();
    assert_eq!(published.tree.tasks[0].notes.len(), 1);
    crate::task_sync::directory::write_folder(
        &binding.repository.main_checkout.join(".engram"),
        &published.tree,
        &binding.profile,
    )
    .unwrap();
    git(&binding.repository.main_checkout, &["add", "--", ".engram"]);
    git(
        &binding.repository.main_checkout,
        &[
            "commit",
            "--quiet",
            "-m",
            "Publish claimed task with foreign note",
        ],
    );
    let oid = git(&binding.repository.main_checkout, &["rev-parse", "HEAD"]);
    let snapshot = crate::task_sync::git::read_task_snapshot(
        &binding.repository.git_directory,
        &binding.project,
        &oid,
    )
    .unwrap();
    let mut selected =
        super::super::super::tests::input(&store, &binding_id, &binding, published.tree.clone());
    selected.intent.direction = Direction::Outgoing;
    selected.intent.local_planning_basis = selected.intent.candidate.planning_fingerprint.clone();
    selected.intent.commit.oid = snapshot.commit.oid;
    selected.intent.commit.tree = snapshot.commit.tree;
    selected.intent.commit.parents = snapshot.commit.parents;
    selected.intent.commit.raw_bytes_fingerprint = snapshot.commit.raw_bytes_fingerprint;
    std::fs::write(
        binding
            .repository
            .git_directory
            .join("engram-task-sync-commits")
            .join(format!("{}.json", selected.intent.operation)),
        crate::canonical::canonical_bytes(&selected.intent.commit).unwrap(),
    )
    .unwrap();
    store.prepare_task_sync_exchange(&selected, at(4)).unwrap();
    store
        .record_task_sync_exchange_progress(&selected, OutgoingProgress::LocalCommitRecorded, at(5))
        .unwrap();
    store
        .record_task_sync_exchange_progress(&selected, OutgoingProgress::PushStarted, at(6))
        .unwrap();
    store
        .record_task_sync_exchange_progress(
            &selected,
            OutgoingProgress::Observed(PublicationObservation::Confirmed { observed_tip: oid }),
            at(7),
        )
        .unwrap();

    // Host B removes N; Host A admits the notes-included withdrawal while holding
    // a Claimed event and ZERO local native notes.
    let mut withdrawn_tree = published.tree.clone();
    withdrawn_tree.tasks[0].notes.clear();
    store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &binding.project,
                actor: &actor("importer-a"),
                tree: &withdrawn_tree,
                export_basis: &published.export_basis,
                profile: &binding.profile,
                complete: true,
                now: at(8),
            },
            "foreign-withdraw-a",
        )
        .unwrap();

    // Exporting on Host A MUST succeed with 0 notes (never falsely rejecting the
    // legitimately withdrawn foreign note from the confirmed Git publication).
    let final_export = store
        .export_task_sync_folder(&binding.project, &binding.profile)
        .unwrap();
    assert_eq!(final_export.tree.tasks[0].notes.len(), 0);
    assert!(store.verify_all().unwrap().is_healthy());
}

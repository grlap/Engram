use super::*;

struct PrivateSelection {
    local: Host,
    peer: Host,
    parent: engram::WorkId,
    task: engram::WorkId,
    private_commit: String,
}

fn select_from_private_merge(root: &Path) -> PrivateSelection {
    let (local, peer) = published_on_a(root, |host| host.work(&["add", "Shared parent"]));
    let parent = exported_id(&local, "Shared parent");
    local.work(&["add", "Local-only task"]);
    local.receipt("export", &[]);
    local.publish("Commit local-only planning");
    peer.work(&[
        "add",
        "Original selection",
        "--under",
        &parent.0.to_string(),
    ]);
    peer.receipt("export", &[]);
    peer.publish("Commit the selected task on the publishing branch");
    let task = exported_id(&peer, "Original selection");

    let preview = Host::new(root, "preview");
    preview.merge_from(&local);
    preview.merge_from(&peer);
    let private_commit = preview.head();
    let selection = Host {
        home: local.home.clone(),
        marker: preview.marker,
    };
    let receipt = select_with_marker_attribution(&selection, &[task]);
    assert_eq!(receipt["changed"], true);
    assert_eq!(local.title(task), "Original selection");
    assert_ref_unavailable(&local.data(), "refs/engram/data/engram-data");
    assert_object_unavailable(&local.data(), &private_commit);
    PrivateSelection {
        local,
        peer,
        parent,
        task,
        private_commit,
    }
}

fn select_with_marker_attribution(selection: &Host, tasks: &[engram::WorkId]) -> Value {
    // Both attribution links use the selection source's spelling.
    let mut select = command(&selection.home, &selection.marker);
    select
        .env("ENGRAM_ACTOR_CONTEXT", "task_sync_selected_commit")
        .args([
            "task-sync",
            "--actor-id",
            "task_sync_selected_commit",
            "--session-id",
            "sync-operator",
            "import",
        ])
        .arg(selection.folder());
    for task in tasks {
        select.arg("--task").arg(task.0.to_string());
    }
    let output = select.arg("--json").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_object_unavailable(repo: &Path, oid: &str) {
    assert_ref_unavailable(repo, &format!("{oid}^{{object}}"));
}

fn assert_ref_unavailable(repo: &Path, revision: &str) {
    let output = Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--verify", "--quiet", revision])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", repo.join(".gitconfig-absent"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{revision}: {output:?}");
    assert!(output.stdout.is_empty(), "{revision}: {output:?}");
}

fn sync_private_selection(
    host: &Host,
    no_push: bool,
    require_full_apply: bool,
) -> engram::work_service::FolderSyncReceipt {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(host.service().sync_task_folder(
            &host.marker,
            &engram::work_service::FolderSyncOptions {
                require_full_apply,
                remote: "origin",
                branch: "engram-data",
                origin_machine: None,
                no_push,
                include_memories: false,
                conflict_action: engram::work_service::SyncConflictAction::None,
            },
            |_| {},
        ))
        .unwrap()
}

#[test]
fn ordinary_sync_adopts_the_original_selection_without_the_private_merge() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let PrivateSelection {
        local,
        peer,
        parent,
        task,
        private_commit,
    } = select_from_private_merge(root);
    let reference = task.0.to_string();
    let project = ProjectId(PROJECT.into());
    let local_store = || SqliteStore::open(project_database_path(&local.home, &project)).unwrap();
    local.work(&["claim", &reference]);
    local.work(&["update", &reference, "--title", "Later local edit"]);
    let active_run = local_store().get_work_item(task).unwrap().active_run_id;
    assert!(active_run.is_some());

    peer.work(&["add", "Independent peer task"]);
    peer.receipt("export", &[]);
    peer.publish("Advance the remote without editing the selected task");
    push(&peer);

    let legacy = local.head();
    let peer_tip = peer.head();
    let receipt = sync_private_selection(&local, false, true);
    let status = receipt.publication_status.as_ref().unwrap();
    assert_eq!(
        status.application,
        engram::work_service::SyncApplication::Complete
    );
    assert_eq!(status.push_attempts, 1);
    for ancestor in [legacy, peer_tip] {
        local.git(&[
            "merge-base",
            "--is-ancestor",
            &ancestor,
            &receipt.local_head,
        ]);
    }
    assert!(
        receipt.pushed && receipt.held_tasks.is_empty(),
        "{receipt:?}"
    );
    assert!(receipt.withheld_tasks.is_empty(), "{receipt:?}");
    let item = local_store().get_work_item(task).unwrap();
    assert_eq!(item.title, "Later local edit");
    assert_eq!(item.parent_id, Some(parent));
    assert_eq!(item.active_run_id, active_run);
    assert!(local_store().verify_all().unwrap().is_healthy());

    let remote = root.join("data.git");
    let receiver = Host::new(root, "receiver");
    receiver.git(&["fetch", remote.to_str().unwrap(), "engram-data"]);
    receiver.git(&["merge", "--ff-only", "FETCH_HEAD"]);
    receiver.receipt("import", &["--empty-basis"]);
    let receiver_store =
        SqliteStore::open(project_database_path(&receiver.home, &project)).unwrap();
    let item = receiver_store.get_work_item(task).unwrap();
    assert_eq!(item.title, "Later local edit");
    assert_eq!(item.parent_id, Some(parent));
    assert!(item.active_run_id.is_none());
    assert!(receiver_store.verify_all().unwrap().is_healthy());
    assert_eq!(exported_id(&receiver, "Later local edit"), task);
    exported_id(&receiver, "Local-only task");
    exported_id(&receiver, "Independent peer task");

    let repeat = sync_private_selection(&local, false, false);
    assert!(!repeat.pushed && repeat.held_tasks.is_empty(), "{repeat:?}");
    assert_eq!(repeat.local_head, receipt.local_head);
    assert_eq!(
        repeat.remote_head.as_deref(),
        Some(receipt.local_head.as_str())
    );
    for repo in [local.data(), receiver.data(), remote] {
        assert_object_unavailable(&repo, &private_commit);
    }
}

#[test]
fn strict_sync_accepts_a_selected_source_already_in_shared_history() {
    for advance in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer) = published_on_a(fixture.path(), |host| host.work(&["add", "Parent"]));
        let parent = exported_id(&local, "Parent");
        peer.work(&["add", "Selected child", "--under", &parent.0.to_string()]);
        peer.receipt("export", &[]);
        peer.publish("Share the selected child");
        push(&peer);
        let task = exported_id(&peer, "Selected child");
        let selection = Host {
            home: local.home.clone(),
            marker: peer.marker.clone(),
        };
        let selected = select_with_marker_attribution(&selection, &[task]);
        assert_eq!(selected["changed"], true);
        let selected_tip = peer.head();
        if advance {
            peer.work(&["add", "Peer after selection"]);
            peer.receipt("export", &[]);
            peer.publish("Advance beyond the shared selection");
            push(&peer);
            assert_ne!(peer.head(), selected_tip);
            local.work(&["add", "Independent before strict publication"]);
        }
        // Only the code branch is shallow. The selected source is shared
        // either at the peer tip or as a proper ancestor of that tip.
        let code_tip = data_worktree::git(local.checkout(), &["rev-parse", "HEAD"]);
        fs::write(local.checkout().join(".git/shallow"), code_tip).unwrap();
        let peer_tip = peer.head();
        if advance {
            let (output, starts) = ordinary::traced_sync(
                &local,
                &fixture.path().join("shared-selection.jsonl"),
                &["--require-full-apply"],
            );
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                starts
                    .iter()
                    .filter(|args| args.iter().any(|arg| arg == "push"))
                    .count(),
                1
            );
            let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(receipt["application"], "complete");
            assert_eq!(receipt["publication"], "pushed");
            assert_eq!(receipt["push_attempts"], 1);
            let tip = ordinary::remote_tip(&fixture.path().join("data.git"));
            assert_ne!(tip, peer_tip);
            assert_eq!(receipt["local_head"], tip);
            assert_eq!(receipt["remote_head"], tip);
            for ancestor in [&selected_tip, &peer_tip] {
                local.git(&["merge-base", "--is-ancestor", ancestor, &tip]);
            }
        } else {
            let equal = sync_private_selection(&local, false, true);
            assert_eq!(equal.local_head, peer.head());
            assert_eq!(
                equal.publication_status.unwrap().publication,
                engram::work_service::SyncPublication::AlreadyEqual
            );
            assert_eq!(local.title(task), "Selected child");
            local.work(&["add", "Independent after selection"]);
            let published = sync_private_selection(&local, false, false);
            assert!(published.publication_status.is_none());
            assert!(published.pushed);
            assert_eq!(
                ordinary::remote_tip(&fixture.path().join("data.git")),
                published.local_head
            );
        }
        let store = SqliteStore::open(project_database_path(
            &local.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap();
        let child = store.get_work_item(task).unwrap();
        assert_eq!(child.parent_id, Some(parent));
        assert_eq!(child.title, "Selected child");
    }
}

#[test]
fn ordinary_sync_holds_a_missing_or_different_selection_without_the_private_merge() {
    let fixture = test_support::temp_home().unwrap();
    let PrivateSelection {
        local,
        peer,
        task,
        private_commit,
        ..
    } = select_from_private_merge(fixture.path());
    let reference = task.0.to_string();
    local.work(&["update", &reference, "--title", "Later edit on both sides"]);
    let remote = fixture.path().join("data.git");
    let check_hold = |flags: &[&str]| {
        let before = ordinary::remote_tip(&remote);
        let (output, commands) =
            ordinary::traced_sync(&local, &fixture.path().join("selection-trace.jsonl"), flags);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(
            !commands
                .iter()
                .any(|args| args.iter().any(|arg| arg == "push"))
        );
        assert_eq!(ordinary::remote_tip(&remote), before);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["pushed"], false);
        assert_eq!(receipt["publication"], "blocked");
        assert_eq!(receipt["push_attempts"], 0);
        assert!(
            receipt["held_tasks"].as_array().unwrap().iter().any(|row| {
                row["task"] == reference && row["reason"] == "selected_planning_pending"
            }),
            "{receipt}"
        );
        assert_eq!(local.title(task), "Later edit on both sides");
        receipt
    };
    // The fixture has not published the peer's selection yet.
    check_hold(&["--require-full-apply"]);

    // Matching the current local edit does not prove the original selection.
    peer.work(&["update", &reference, "--title", "Later edit on both sides"]);
    peer.receipt("export", &[]);
    peer.publish("Publish a version different from the original selection");
    push(&peer);
    check_hold(&[]);
    local.work(&["add", "Independent local retry edit"]);
    let retry = check_hold(&[]);
    assert_ne!(retry["local_head"], retry["remote_head"]);
    assert_object_unavailable(&local.data(), &private_commit);
}

#[test]
fn selective_import_survives_older_sync_ref_and_unrelated_hold() {
    let fixture = test_support::temp_home().unwrap();
    let flags = ["--include-memories"];
    let mut busy = String::new();
    let mut claimed = String::new();
    let mut shared = String::new();
    let mut dependent = String::new();
    let mut linked = String::new();
    let (local, peer) = published_on_a_with_flags(fixture.path(), &flags, |host| {
        shared = host.add_ref("Shared prerequisite");
        dependent = host.add_ref("Existing dependent");
        linked = host.add_ref("Another dependent");
        busy = host.add_ref("Busy");
        host.work(&["claim", &busy]);
        claimed = host.add_ref("Claimed dependent");
        host.work(&["claim", &claimed]);
    });
    let project = ProjectId(PROJECT.into());
    let identify = |host: &Host, reference: &str| {
        SqliteStore::open(project_database_path(&host.home, &project))
            .unwrap()
            .resolve_work_ref(&project, reference)
            .unwrap()
            .work_id
    };
    let shared_id = identify(&local, &shared);
    let dependent_id = identify(&local, &dependent);
    let linked_id = identify(&local, &linked);
    let claimed_id = identify(&local, &claimed);
    let held = identify(&local, &busy);
    let held_ref = held.0.to_string();
    let sync_ref = "refs/engram/data/engram-data";
    local.git(&["update-ref", sync_ref, "HEAD"]);

    let root = peer.add_ref("Earlier parent");
    peer.work(&["update", &dependent, "--after", &root]);
    peer.work(&["update", &linked, "--after", &root]);
    peer.work(&["update", &claimed, "--after", &root]);
    let other = peer.add_ref("Unrelated peer addition");
    let other_id = identify(&peer, &other);
    let leaf = peer.add_ref_under("Earlier child", Some(&root));
    let independent = peer.add_ref_under("Peer child", Some(&root));
    let peer_child = identify(&peer, &independent);
    remember_for_task(&peer, "peer-rule", "Peer rule", peer_child);
    peer.receipt("export", &flags);
    peer.publish("Create the tree before the selected revision");
    peer.work(&["update", &root, "--title", "Selected parent"]);
    peer.work(&["update", &leaf, "--title", "Selected child"]);
    peer.work(&["update", &shared, "--title", "Selected prerequisite"]);
    let late = peer.add_ref_under("New sibling", Some(&root));
    peer.work(&["update", &late, "--after", &shared]);
    // Include a priority change so the unrelated task must wait even
    // though ordinary sync can apply a title-only edit during a live claim.
    peer.work(&[
        "update",
        &held_ref,
        "--title",
        "Peer edit",
        "--priority",
        "0",
    ]);
    peer.receipt("export", &flags);
    peer.publish("Publish selected tree and unrelated edit");
    let parent = identify(&peer, &root);
    let child = identify(&peer, &leaf);
    let sibling = identify(&peer, &late);
    // Read the selection into the same store through a second checkout.
    // The ordinary checkout still lacks the preview object entirely.
    let preview = Host {
        home: local.home.clone(),
        marker: peer.marker.clone(),
    };
    let selection = select_with_marker_attribution(&preview, &[shared_id, parent, child, sibling]);
    assert_eq!(selection["changed"], true);
    // The preview checkout already contains the selection. The receiver still
    // compares against its earlier export until ordinary admission.
    let basis = super::super::basis::inspect(&local.home, &preview.marker, true);
    assert_eq!(basis["plain"]["pending"], 4);
    assert_eq!(basis["plain"]["disk"]["comparison_commit"], local.head());
    assert_eq!(basis["memory_participation"], "unknown");
    let missing = local.sync("import", &["--dry-run", "--include-memories"]);
    assert_eq!(missing.status.code(), Some(3), "{missing:?}");
    let missing: Value = serde_json::from_slice(&missing.stdout).unwrap();
    let commit = peer.head();
    assert!(
        missing["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["task"] == parent.0.to_string()
                && row["reason"] == "selected_planning_pending"
                && row["detail"]
                    .as_str()
                    .is_some_and(|s| s.contains(&commit) && s.contains("unavailable"))),
        "{missing}"
    );
    local.git(&["fetch", peer.checkout().to_str().unwrap(), "engram-data"]);
    local.git(&["switch", "-c", "preview", "FETCH_HEAD"]);
    let intermediate_holds = [
        parent,
        child,
        sibling,
        peer_child,
        shared_id,
        dependent_id,
        linked_id,
        claimed_id,
    ];
    check_stale_sibling(&local, &intermediate_holds);
    local.git(&["switch", "engram-data"]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let sync = |host: &Host| {
        runtime.block_on(host.service().sync_task_folder(
            &host.marker,
            &engram::work_service::FolderSyncOptions {
                require_full_apply: false,
                remote: "origin",
                branch: "engram-data",
                origin_machine: None,
                no_push: false,
                include_memories: true,
                conflict_action: engram::work_service::SyncConflictAction::None,
            },
            |_| {},
        ))
    };
    local.work(&[
        "update",
        &child.0.to_string(),
        "--title",
        "Early local edit",
    ]);
    let native = local.add_ref_under("Native child", Some(&parent.0.to_string()));
    let native_id = identify(&local, &native);
    remember_for_task(&local, "child-rule", "Child rule", native_id);
    let (code, message) = local.refusal("export", &flags);
    assert_eq!(code, "task_sync_import_conflict");
    assert!(message.contains("selected commit"), "{message}");
    // The remote has not advanced yet. Report the deferred UUIDs instead
    // of claiming convergence or publishing the edit without its parent.
    let pending = sync(&local).unwrap();
    assert!(!pending.pushed);
    let check_withheld = |receipt: &engram::work_service::FolderSyncReceipt| {
        assert_eq!(receipt.withheld_tasks.len(), 1);
        assert_eq!(receipt.withheld_tasks[0].task, native_id);
        assert_eq!(receipt.withheld_tasks[0].blocked_by, parent);
    };
    check_withheld(&pending);
    assert_eq!(local.title(shared_id), "Selected prerequisite");
    assert!(
        pending
            .withheld_memories
            .iter()
            .any(|item| item.key == "child-rule")
    );
    let deferred: std::collections::BTreeSet<_> =
        pending.held_tasks.iter().map(|row| row.task).collect();
    assert_eq!(
        deferred,
        [parent, child, sibling, shared_id].into_iter().collect()
    );
    // The intermediate tip has older planning for two UUIDs and lacks the
    // sibling entirely. It stays the local ref when the peer publishes all three.
    peer.git(&["push", "origin", "HEAD^:refs/heads/engram-data"]);
    let stale = sync(&local).unwrap();
    check_withheld(&stale);
    assert_eq!(local.title(other_id), "Unrelated peer addition");
    assert!(
        stale.held_tasks.iter().any(|row| row.task == peer_child
            && row
                .detail
                .as_deref()
                .is_some_and(|s| s.contains("peer-rule"))),
        "{stale:?}"
    );
    let peer_rule = || {
        local.verbs().memories(
            &engram::verbs::MemoriesInput {
                query: Some("peer-rule".into()),
                full: true,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
    };
    assert!(peer_rule().is_err());
    assert_eq!(stale.local_head, stale.remote_head.clone().unwrap());
    assert_eq!(
        stale
            .held_tasks
            .iter()
            .map(|row| row.task)
            .collect::<std::collections::BTreeSet<_>>(),
        intermediate_holds.into_iter().collect()
    );
    assert_eq!(local.title(parent), "Selected parent");
    assert_eq!(local.title(child), "Early local edit");
    assert_eq!(local.title(shared_id), "Selected prerequisite");
    // The peer added a prerequisite on this existing task. Editing it
    // locally must still let sync reach the fetched overlap comparison.
    local.work(&["update", &dependent, "--title", "Local dependent"]);
    // An incoming successor can advance the parent without competing
    // with the native child that is still waiting to be published.
    peer.work(&["update", &root, "--title", "Published parent"]);
    peer.receipt("export", &flags);
    peer.publish("Advance the parent after the preview");
    push(&peer);
    let overlap = format!("{:#}", sync(&local).unwrap_err());
    assert!(
        overlap.contains("local_planning_changed") && overlap.contains(&dependent_id.0.to_string()),
        "{overlap}"
    );
    assert_eq!(local.title(dependent_id), "Local dependent");
    // The peer withdraws the competing link, leaving the local title
    // unopposed. A second link exists only in Git while a local child
    // waits behind its owner. Both edits must survive the same retry.
    let nested = local.add_ref_under("Child of waiting dependent", Some(&linked));
    let nested_id = identify(&local, &nested);
    peer.work(&["update", &dependent, "--drop-after", &root]);
    peer.work(&["update", &linked, "--title", "Updated dependent"]);
    peer.receipt("export", &flags);
    peer.publish("Withdraw one prerequisite and advance the other dependent");
    push(&peer);
    let error = format!("{:#}", sync(&local).unwrap_err());
    let check_tree = |host: &Host, imported_title: Option<&str>| {
        let project = ProjectId(PROJECT.into());
        let store = SqliteStore::open(project_database_path(&host.home, &project)).unwrap();
        let p = store.get_work_item(parent).unwrap();
        let c = store.get_work_item(child).unwrap();
        let s = store.get_work_item(sibling).unwrap();
        assert_eq!(
            store.get_work_item(peer_child).unwrap().parent_id,
            Some(parent)
        );
        assert_eq!(s.lifecycle, engram::WorkLifecycle::Open, "{error}");
        assert_eq!((s.parent_id, s.root_id), (Some(parent), parent));
        assert_eq!(s.title, "New sibling");
        assert_eq!(
            (p.lifecycle, c.lifecycle),
            (engram::WorkLifecycle::Open, engram::WorkLifecycle::Open),
            "{error}"
        );
        if let Some(title) = imported_title {
            for id in [parent, child, sibling] {
                let baseline = store
                    .task_sync_imported_baseline(&project, id)
                    .unwrap()
                    .expect("receiver retains the imported baseline");
                assert_eq!(baseline.id, id);
                if id == child {
                    assert_eq!(baseline.parent_id, Some(parent));
                    assert_eq!(baseline.title, title);
                }
            }
        }
        assert_eq!(p.title, "Published parent");
        assert_eq!(c.title, "Early local edit");
        assert_eq!((c.parent_id, c.root_id), (Some(parent), parent));
    };
    check_tree(&local, Some("Selected child"));
    assert!(error.contains("active_run"), "{error}");
    assert_eq!(local.title(held), "Busy");
    assert_eq!(peer_rule().unwrap().value["body"], "Peer rule");
    assert!(error.contains(&claimed_id.0.to_string()), "{error}");

    assert_eq!(local.title(dependent_id), "Local dependent");
    assert_eq!(local.title(linked_id), "Updated dependent");
    local.work(&["update", &held_ref, "--release", "--reason", "Finished"]);
    // The selection was admitted while this dependent still had a run.
    // A later withdrawal must let its independent local edit through.
    local.work(&["update", &claimed, "--release", "--reason", "Finished"]);
    local.work(&["update", &claimed, "--title", "Edited after release"]);
    let after_release = local.add_ref_under("Child after release", Some(&claimed));
    let after_release_id = identify(&local, &after_release);
    peer.work(&["update", &claimed, "--drop-after", &root]);
    peer.receipt("export", &flags);
    peer.publish("Withdraw the held link after selection admission");
    push(&peer);
    let retry = sync(&local).unwrap();
    assert!(retry.pushed && retry.held_tasks.is_empty(), "{retry:?}");
    assert!(retry.withheld_tasks.is_empty() && retry.withheld_memories.is_empty());
    assert_eq!(local.title(held), "Peer edit");
    sync(&peer).unwrap();
    check_tree(&peer, None);
    assert_eq!(peer.title(dependent_id), "Local dependent");
    assert_eq!(peer.title(claimed_id), "Edited after release");
    assert_eq!(peer.title(shared_id), "Selected prerequisite");
    let store = SqliteStore::open(project_database_path(&peer.home, &project)).unwrap();
    let memory = peer
        .verbs()
        .memories(
            &engram::verbs::MemoriesInput {
                query: Some("child-rule".into()),
                full: true,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    assert_eq!(memory.value["body"], "Child rule");
    assert_eq!(
        store.get_work_item(nested_id).unwrap().parent_id,
        Some(linked_id)
    );
    let received_child = store.get_work_item(after_release_id).unwrap();
    assert_eq!(received_child.parent_id, Some(claimed_id));
    assert_eq!(received_child.title, "Child after release");
    let received = store.get_work_item(native_id).unwrap();
    assert_eq!(received.parent_id, Some(parent));
    let repeat = sync(&local).unwrap();
    assert!(!repeat.pushed && repeat.held_tasks.is_empty(), "{repeat:?}");
    assert_eq!(Some(repeat.local_head), repeat.remote_head);
    check_tree(&local, Some("Early local edit"));
}

fn remember_for_task(host: &Host, key: &str, body: &str, target: engram::WorkId) {
    super::super::work(
        &host.home,
        &host.marker,
        &[
            "remember",
            body,
            "--key",
            key,
            "--retires-with",
            &format!("local:{}", target.0),
        ],
    );
}

fn check_stale_sibling(local: &Host, pending: &[engram::WorkId]) {
    // The sibling edits priority but carries the older title. Preview
    // ordinary admission without moving the local import head.
    local.git(&["switch", "-c", "stale", "preview^"]);
    let parent = pending[0];
    let mut document = local.task_file(parent);
    document["priority"] = Value::from(if document["priority"] == 0 { 2 } else { 0 });
    fs::write(
        local
            .folder()
            .join("tasks")
            .join(format!("{}.json", parent.0)),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    local.commit("Change only priority on a sibling");
    let preview = local.sync(
        "import",
        &["--branch", "stale", "--dry-run", "--include-memories"],
    );
    assert_eq!(preview.status.code(), Some(3), "{preview:?}");
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let rows = preview["tasks"].as_array().unwrap();
    for id in pending {
        assert!(
            rows.iter().any(|row| row["task"] == id.0.to_string()
                && row["reason"] == "selected_planning_pending"),
            "{rows:?}"
        );
    }
}

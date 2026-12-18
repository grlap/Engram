use super::*;

fn seal(host: &Host, task: engram::WorkId) -> Vec<u8> {
    let path = project_database_path(&host.home, &ProjectId(PROJECT.into()));
    let db = rusqlite::Connection::open(path).unwrap();
    let rows = db
        .prepare("SELECT seal_json FROM work_completion_seals WHERE work_id=?1")
        .unwrap()
        .query_map([task.0.to_string()], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1);
    rows.into_iter().next().unwrap()
}

fn completion(host: &Host, task: engram::WorkId) -> Value {
    let project = ProjectId(PROJECT.into());
    let db = SqliteStore::open(project_database_path(&host.home, &project)).unwrap();
    let tree = db
        .export_task_sync_folder(
            &project,
            &ExportProfile {
                include_notes: false,
                origin_machine: None,
            },
        )
        .unwrap()
        .tree;
    let doc = tree.tasks.iter().find(|doc| doc.id == task).unwrap();
    serde_json::to_value(doc.completion.as_ref().unwrap()).unwrap()
}

fn choose(incoming: bool) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let reference = local.add_ref("Shared task");
    let other = local.add_ref("Other");
    if incoming {
        let id = local.add_ref("Held");
        local.work(&["claim", &id]);
    }
    publish_seed(&local, &peer, false);
    let (task, sibling, held) = if incoming {
        let [task, sibling, held] = sync_task_ids(&local, ["Shared task", "Other", "Held"]);
        (task, sibling, Some(held.0.to_string()))
    } else {
        let [task, sibling] = sync_task_ids(&local, ["Shared task", "Other"]);
        (task, sibling, None)
    };
    if let Some(id) = &held {
        start_at_confirmed_head(&local);
        peer.work(&["update", id, "--title", "Held on peer"]);
        complete(&peer, id, "Finished on peer");
        publish_peer_edit(&peer, false, "Edit held task");
        let pending = ordinary_sync_output(&local, &[]);
        assert!(!pending.status.success());
        assert!(String::from_utf8_lossy(&pending.stderr).contains("active_run"));
        local.work(&["update", id, "--title", "Held locally"]);
        local.work(&["update", id, "--release", "--reason", "Ready"]);
    }
    let now = chrono::Utc::now();
    for (host, actor, seconds) in [(&local, "first", 0), (&peer, "second", 1)] {
        let verbs = engram::verbs::AgentVerbs::new(
            project_database_path(&host.home, &ProjectId(PROJECT.into())),
            ProjectId(PROJECT.into()),
            actor.into(),
            engram::SessionId(actor.into()),
            None,
        );
        verbs
            .claim(
                engram::verbs::ClaimInput {
                    work_ref: reference.clone(),
                    ttl_seconds: None,
                    recover: None,
                },
                now,
            )
            .unwrap();
        verbs
            .done(
                engram::DoneInput {
                    work_ref: Some(reference.clone()),
                    summary: Some("Completed".into()),
                    ..Default::default()
                },
                now + chrono::Duration::seconds(seconds),
            )
            .unwrap();
    }
    peer.work(&["update", &other, "--title", "Independent"]);
    let seals = [seal(&local, task), seal(&peer, task)];
    assert_ne!(seals[0], seals[1]);
    run_sync(&peer, &[]);
    let before = remote_tip(&remote);
    let comparison = fixture.path().join("comparison");
    let opened = sync_cli(
        &local,
        &["sync"],
        &["--comparison-dir", comparison.to_str().unwrap()],
    );
    assert_eq!(opened.status.code(), Some(1));
    let diagnostic = String::from_utf8(opened.stderr).unwrap();
    let conflict = conflict_id_from_stderr(&diagnostic);
    assert!(diagnostic.contains("merge has conflicts"));
    assert!(diagnostic.contains("--resolve-conflict"));
    assert!(diagnostic.contains(&task.0.to_string()));
    assert_ne!(conflict, task.0.to_string());
    assert!(!diagnostic.contains("Shared task") && !diagnostic.contains("Independent"));
    let rows: Vec<Value> =
        serde_json::from_slice(&fs::read(comparison.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    assert_eq!(rows.len(), 1 + usize::from(held.is_some()));
    assert!(rows.iter().any(|row| row["task"] == task.0.to_string()));
    let dir = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict)
        .join(".engram");
    let file = dir.join(format!("tasks/{}.json", task.0));
    let envelope = dir.join("project.json");
    if fs::read_to_string(&envelope).unwrap().contains("<<<<<<<") {
        fs::write(envelope, sync_file(&local, ".engram/project.json")).unwrap();
    }
    let path = format!(".engram/tasks/{}.json", task.0);
    let original_bytes = sync_file(&local, &path);
    let ours: Value = serde_json::from_slice(&original_bytes).unwrap();
    let theirs = sync_task_file(&peer, task);
    let mut chosen = if incoming {
        theirs.clone()
    } else {
        ours.clone()
    };
    let resume = || sync_cli(&local, &["sync"], &["--resolve-conflict", &conflict]);
    let local_tip = sync_head(&local);
    let refused = |id: &str, private: Option<&str>, cause: &str| {
        let invalid = if let Some(name) = private {
            let retry = fixture.path().join(name);
            sync_cli(
                &local,
                &["sync"],
                &[
                    "--resolve-conflict",
                    &conflict,
                    "--comparison-dir",
                    retry.to_str().unwrap(),
                ],
            )
        } else {
            resume()
        };
        assert_eq!(invalid.status.code(), Some(1));
        let reason = String::from_utf8(invalid.stderr).unwrap();
        assert!(reason.contains(cause), "{reason}");
        assert!(reason.contains(id));
        assert_eq!(conflict_id_from_stderr(&reason), conflict);
        assert!(reason.contains(&format!("--resolve-conflict {conflict}")));
        if private.is_some() {
            let args = printed_sync_args(&reason);
            let next = args
                .iter()
                .find_map(|arg| arg.strip_prefix("--comparison-dir="))
                .unwrap();
            assert!(!fixture.path().join(next).exists());
        }
        assert!(!reason.contains("Shared task") && !reason.contains("Independent"));
        assert!(!reason.contains("private-file-content"));
        assert!(!reason.contains("private-invalid-date"));
        assert!(!reason.contains("private-invalid-state"));
        assert!(!reason.contains("Finished on peer") && !reason.contains("Held locally"));
        assert_eq!(remote_tip(&remote), before);
        assert_eq!(sync_head(&local), local_tip);
    };
    let task_id = task.0.to_string();
    if let Some(id) = &held {
        let row = rows.iter().find(|row| row["task"] == id.as_str()).unwrap();
        let path = dir.join(format!("tasks/{id}.json"));
        fs::write(&file, &original_bytes).unwrap();
        fs::write(&path, row["local"].as_str().unwrap()).unwrap();
        refused(id, None, "cannot reopen a completed task");
        assert_eq!(title_ref(&local, id), "Held locally");
        fs::write(path, row["incoming"].as_str().unwrap()).unwrap();
        fs::write(&file, b"<<<<<<< private-file-content\n").unwrap();
        refused(&task_id, Some("markers"), "Git conflict markers");
    } else {
        fs::write(&file, b"private-file-content\xff").unwrap();
        refused(&task_id, Some("encoding"), "UTF-8");
        fs::remove_file(&file).unwrap();
        refused(&task_id, Some("missing"), "Missing task file");
    }
    let invalid_choice = |doc: &Value, private: Option<&str>, cause: &str| {
        fs::write(&file, serde_json::to_vec_pretty(doc).unwrap()).unwrap();
        refused(&task_id, private, cause);
    };
    let mut mixed = ours.clone();
    mixed["completion"]["actor"] = theirs["completion"]["actor"].clone();
    invalid_choice(
        &mixed,
        incoming.then_some("retry"),
        "actor and completion time together",
    );
    mixed["completion"]["completed_at"] = "private-invalid-date".into();
    invalid_choice(
        &mixed,
        (!incoming).then_some("malformed"),
        "completion.completed_at",
    );
    let mut invalid = chosen.clone();
    invalid["lifecycle"] = "private-invalid-state".into();
    invalid_choice(
        &invalid,
        incoming.then_some("lifecycle"),
        "Invalid lifecycle",
    );
    invalid["lifecycle"] = chosen["lifecycle"].clone();
    if incoming {
        invalid["completion"]["summary"] = "   ".into();
        invalid_choice(&invalid, Some("empty"), "empty reported completion");
    } else {
        invalid["lifecycle"] = "open".into();
        invalid_choice(&invalid, None, "lifecycle disagree");
    }
    if incoming {
        chosen["completion"]["summary"] = "Corrected text".into();
        fs::write(&file, serde_json::to_vec_pretty(&chosen).unwrap()).unwrap();
    } else {
        fs::write(&file, &original_bytes).unwrap();
    }
    let resolved = resume();
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let merged = remote_tip(&remote);
    assert_ne!(merged, before);
    assert_eq!(
        sync_task_file(&local, task)["completion"],
        chosen["completion"]
    );
    if !incoming {
        assert_eq!(sync_file(&local, &path), original_bytes);
        // Branch the closed fixture before receipt. The same resolution
        // must work on a fast-forward and beside an unrelated local export.
        let snapshot = test_support::DirSnapshot::capture(fixture.path());
        resolve_later_title(&snapshot, task, &chosen["completion"]);
        let divergent = test_support::temp_home().unwrap();
        let (_, receiver, upstream) = restore_hosts(divergent.path(), &snapshot);
        receiver.work(&["update", &other, "--title", "Receiver edit"]);
        run_sync(&receiver, &[]);
        let combined = remote_tip(&upstream);
        assert_ne!(combined, merged);
        assert_eq!(sync_head(&receiver), combined);
        assert_eq!(completion(&receiver, task), chosen["completion"]);
        assert_eq!(receiver.title(sibling), "Receiver edit");
        assert_eq!(sync_task_file(&receiver, sibling)["title"], "Receiver edit");
        assert_eq!(seal(&receiver, task), seals[1]);
        run_sync(&receiver, &[]);
        assert_eq!(remote_tip(&upstream), combined);
    }
    run_sync(&peer, &[]);
    for (host, original) in [(&local, &seals[0]), (&peer, &seals[1])] {
        if let Some(id) = &held {
            assert_eq!(title_ref(host, id), "Held on peer");
        }
        assert_eq!(completion(host, task), chosen["completion"]);
        assert_eq!(host.title(sibling), "Independent");
        run_sync(host, &[]);
        assert_eq!(sync_head(host), merged);
        assert_eq!(remote_tip(&remote), merged);
        assert_eq!(completion(host, task), chosen["completion"]);
        assert_eq!(&seal(host, task), original);
    }
    let losing = if incoming { &local } else { &peer };
    let path = project_database_path(&losing.home, &ProjectId(PROJECT.into()));
    assert!(
        SqliteStore::open(path)
            .unwrap()
            .verify_all()
            .unwrap()
            .is_healthy()
    );
    if !incoming {
        refuse_unverified(&local, &peer, task, &before, &merged, &chosen, &seals);
    }
}

fn resolve_later_title(snapshot: &test_support::DirSnapshot, task: engram::WorkId, winner: &Value) {
    let trial = test_support::temp_home().unwrap();
    let (sender, receiver, upstream) = restore_hosts(trial.path(), snapshot);
    let original = seal(&receiver, task);
    let path = format!("tasks/{}.json", task.0);
    // Both edits descend from the receiver's completed version. Only the
    // sender has the earlier decision in its history.
    for (host, title) in [(&sender, "Sender title"), (&receiver, "Receiver title")] {
        host.git(&["merge", "--ff-only", &sync_head(host)]);
        let mut doc: engram::task_sync::TaskDocument =
            serde_json::from_value(host.task_file(task)).unwrap();
        doc.title = title.into();
        let mut bytes = serde_json::to_vec_pretty(&doc).unwrap();
        bytes.push(b'\n');
        fs::write(host.folder().join(&path), bytes).unwrap();
        host.commit(title);
    }
    // A newer merge with a non-UTF-8 marker must not hide the decision.
    let body = trial.path().join("message");
    fs::write(
        &body,
        b"Merge shared project task data\n\nEngram-Completion-Choices-v1: \xff\n",
    )
    .unwrap();
    let newer = data_worktree::git(
        &sender.data(),
        &identity(&[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit-tree",
            "--no-gpg-sign",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-p",
            "HEAD^",
            "-F",
            &data_worktree::git_path(&body),
        ]),
    );
    let newer = std::str::from_utf8(&newer).unwrap().trim();
    assert!(data_worktree::git(&sender.data(), &["cat-file", "commit", newer]).contains(&0xff));
    // A second merge has a correctly bound marker and a repaired result,
    // but its other parent has an undecodable task. Keep searching past both.
    let tree = data_worktree::git(&sender.data(), &["rev-parse", "HEAD^{tree}"]);
    let tree = std::str::from_utf8(&tree).unwrap().trim();
    let mut malformed = sender.task_file(task);
    malformed["lifecycle"] = "mistyped".into();
    fs::write(
        sender.folder().join(&path),
        serde_json::to_vec_pretty(&malformed).unwrap(),
    )
    .unwrap();
    sender.commit("Invalid historical lifecycle");
    let parent = sender.head();
    let message = format!(
        "Merge shared project task data\n\nEngram-Completion-Choices-v1: {newer} {parent} {tree} {}",
        task.0
    );
    let repaired = data_worktree::git(
        &sender.data(),
        &identity(&[
            "commit-tree",
            "--no-gpg-sign",
            tree,
            "-p",
            newer,
            "-p",
            &parent,
            "-m",
            &message,
        ]),
    );
    let repaired = std::str::from_utf8(&repaired).unwrap().trim();
    sender.git(&["merge", "--ff-only", repaired]);
    sender.git(&[
        "push",
        "origin",
        &format!("{repaired}:refs/heads/engram-data"),
    ]);
    receiver.receipt("import", &[]);
    start_at_confirmed_head(&receiver);
    let opened = ordinary_sync_output(&receiver, &[]);
    assert!(!opened.status.success());
    let conflict = conflict_id_from_stderr(&String::from_utf8_lossy(&opened.stderr));
    let dir = receiver
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict)
        .join(".engram");
    let mut resolution = sender.task_file(task);
    resolution["title"] = "Resolved title".into();
    fs::write(
        dir.join(path),
        serde_json::to_vec_pretty(&resolution).unwrap(),
    )
    .unwrap();
    run_sync(&receiver, &["--resolve-conflict", &conflict]);
    let tip = remote_tip(&upstream);
    let message = data_worktree::git(receiver.checkout(), &["show", "-s", "--format=%B", &tip]);
    assert!(!String::from_utf8_lossy(&message).contains("Engram-Completion-Choices"));
    assert_eq!(&completion(&receiver, task), winner);
    assert_eq!(receiver.title(task), "Resolved title");
    assert_eq!(seal(&receiver, task), original);
    run_sync(&receiver, &[]);
    assert_eq!(remote_tip(&upstream), tip);
}

fn refuse_unverified(
    local: &Host,
    peer: &Host,
    task: engram::WorkId,
    before: &str,
    merged: &str,
    chosen: &Value,
    seals: &[Vec<u8>; 2],
) {
    // Both competing completions and the usual merge subject, but no
    // explicit resolution. Reusing the peer's exact tree cannot grant one.
    let ordinary = data_worktree::git(
        local.checkout(),
        &identity(&[
            "commit-tree",
            "--no-gpg-sign",
            &format!("{before}^{{tree}}"),
            "-p",
            merged,
            "-p",
            before,
            "-m",
            "Merge shared project task data",
        ]),
    );
    let ordinary = std::str::from_utf8(&ordinary).unwrap().trim();
    local.git(&[
        "push",
        "origin",
        &format!("{ordinary}:refs/heads/engram-data"),
    ]);
    let refused = sync_cli(peer, &["sync"], &[]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported_fields"));
    assert_eq!(sync_head(peer), merged);
    assert_eq!(seal(peer, task), seals[1]);

    // A marker bound to real parents and the result tree still cannot
    // authorize a one-sided edit. Only the ordinary commit changed the
    // completion relative to the merge base. Its sibling kept our tree.
    let git_text = |args: &[&str]| {
        String::from_utf8(data_worktree::git(local.checkout(), &identity(args)))
            .unwrap()
            .trim()
            .to_owned()
    };
    let sibling = git_text(&[
        "commit-tree",
        "--no-gpg-sign",
        &format!("{merged}^{{tree}}"),
        "-p",
        merged,
        "-m",
        "Keep the agreed tree",
    ]);
    let tree = git_text(&["rev-parse", &format!("{ordinary}^{{tree}}")]);
    let message = format!(
        "Merge shared project task data\n\nEngram-Completion-Choices-v1: {sibling} {ordinary} {tree} {}",
        task.0
    );
    let marked = git_text(&[
        "commit-tree",
        "--no-gpg-sign",
        &tree,
        "-p",
        &sibling,
        "-p",
        ordinary,
        "-m",
        &message,
    ]);
    local.git(&[
        "push",
        "origin",
        &format!("{marked}:refs/heads/engram-data"),
    ]);
    let refused = sync_cli(local, &["sync"], &[]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported_fields"));
    assert_eq!(sync_head(local), merged);
    assert_eq!(completion(local, task), chosen["completion"]);
    assert_eq!(seal(local, task), seals[0]);
}

#[test]
fn explicit_completion_choice_distinguishes_reopen_from_one_sided_rewrite() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let reference = local.add_ref("Agreed");
    complete(&local, &reference, "Finished");
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    let task = sync_task_id(&local, "Agreed");
    let base = sync_head(&local);
    let agreed = sync_task_file(&local, task);
    let path = format!("tasks/{}.json", task.0);
    let mut edit: engram::task_sync::TaskDocument = serde_json::from_value(agreed.clone()).unwrap();
    let write = |host: &Host, doc: &engram::task_sync::TaskDocument| {
        let mut bytes = serde_json::to_vec_pretty(doc).unwrap();
        bytes.push(b'\n');
        fs::write(host.folder().join(&path), bytes).unwrap();
    };
    edit.title = "Peer title".into();
    write(&peer, &edit);
    peer.commit("Edit title only");
    push(&peer);
    let snapshot = test_support::DirSnapshot::capture(fixture.path());

    local
        .service()
        .work_update_on(
            Some(&reference),
            engram::WorkUpdateInput::Reopen {
                reason: "More work".into(),
                idempotency_key: "reopen".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    local.work(&["update", &reference, "--title", "Local title"]);
    let opened = ordinary_sync_output(&local, &[]);
    assert!(!opened.status.success());
    let conflict = conflict_id_from_stderr(&String::from_utf8_lossy(&opened.stderr));
    let dir = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict)
        .join(".engram");
    fs::write(
        dir.join(&path),
        sync_file(&local, &format!(".engram/{path}")),
    )
    .unwrap();
    run_sync(&local, &["--resolve-conflict", &conflict]);
    assert_eq!(remote_tip(&remote), sync_head(&local));
    assert_eq!(sync_task_file(&local, task)["lifecycle"], "open");
    assert_eq!(local.title(task), "Local title");
    let message = data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%B", &sync_head(&local)],
    );
    assert!(!String::from_utf8_lossy(&message).contains("Engram-Completion-Choices"));

    // Replay from the same agreed completion. Both siblings edit the
    // title, but only the second changes the completion time.
    let other = test_support::temp_home().unwrap();
    let (receiver, author, remote) = restore_hosts(other.path(), &snapshot);
    let original = seal(&receiver, task);
    let left = author.head();
    edit.title = "Conflicting title".into();
    edit.completion.as_mut().unwrap().completed_at += chrono::Duration::seconds(1);
    write(&author, &edit);
    author.git(&["add", "--", &format!(".engram/{path}")]);
    let git_text = |args: &[&str]| {
        String::from_utf8(data_worktree::git(&author.data(), &identity(args)))
            .unwrap()
            .trim()
            .to_owned()
    };
    let tree = git_text(&["write-tree"]);
    let right = git_text(&[
        "commit-tree",
        &tree,
        "-p",
        &base,
        "-m",
        "Change title and time",
    ]);
    let message = format!(
        "Merge shared project task data\n\nEngram-Completion-Choices-v1: {left} {right} {tree} {}",
        task.0
    );
    let marked = git_text(&[
        "commit-tree",
        &tree,
        "-p",
        &left,
        "-p",
        &right,
        "-m",
        &message,
    ]);
    author.git(&[
        "push",
        "origin",
        &format!("{marked}:refs/heads/engram-data"),
    ]);
    // Keep the receiver free of an open editor so the next attempt
    // independently evaluates the second, ancestor-only wrapper.
    let refused = ordinary_sync_output(&receiver, &["--require-full-apply", "--no-push"]);
    assert!(!refused.status.success());
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert!(reason.contains("unsupported_fields"), "{reason}");
    assert_eq!(sync_head(&receiver), base);
    assert_eq!(completion(&receiver, task), agreed["completion"]);
    assert_eq!(seal(&receiver, task), original);

    // A two-parent wrapper around a fast-forward is not a divergent
    // admission refusal, even with the correct result and actor pair.
    let message = format!(
        "Merge shared project task data\n\nEngram-Completion-Refusal-v1: {base} {marked} {tree} {}",
        task.0
    );
    let wrapper = git_text(&[
        "commit-tree",
        &tree,
        "-p",
        &base,
        "-p",
        &marked,
        "-m",
        &message,
    ]);
    author.git(&[
        "push",
        "origin",
        &format!("{wrapper}:refs/heads/engram-data"),
    ]);
    let refused = ordinary_sync_output(&receiver, &["--require-full-apply", "--no-push"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported_fields"));
    assert_eq!(sync_head(&receiver), base);

    // The fast-forward marker requires the ancestor first. A marker
    // describing the reversed parents exactly still fails that check.
    let message = format!(
        "Merge shared project task data\n\nEngram-Completion-Fast-Forward-v1: {wrapper} {base} {tree} {}",
        task.0
    );
    let reversed = git_text(&[
        "commit-tree",
        &tree,
        "-p",
        &wrapper,
        "-p",
        &base,
        "-m",
        &message,
    ]);
    author.git(&[
        "push",
        "origin",
        &format!("{reversed}:refs/heads/engram-data"),
    ]);
    // Use the original receiver snapshot without a strict publication
    // obligation and fetch the complete chain of invalid markers.
    let fresh = test_support::temp_home().unwrap();
    let (receiver, _, _) = restore_hosts(fresh.path(), &snapshot);
    receiver.git(&["remote", "set-url", "origin", remote.to_str().unwrap()]);
    let refused = ordinary_sync_output(&receiver, &[]);
    assert!(!refused.status.success());
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert!(reason.contains("unsupported_fields"), "{reason}");
    assert!(reason.contains("conflict_id="), "{reason}");
    assert_eq!(sync_head(&receiver), base);
    assert_eq!(completion(&receiver, task), agreed["completion"]);
    assert_eq!(seal(&receiver, task), original);
}

#[test]
fn explicit_completion_choice_accepts_incoming_and_preserves_seals() {
    choose(true);
}

#[test]
fn explicit_completion_choice_after_clean_merge_on_completed_base() {
    completed_base_choice(false);
}

#[test]
fn explicit_completion_choice_on_first_fast_forward() {
    completed_base_choice(true);
}

fn completed_base_choice(fast_forward: bool) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, upstream) = new_hosts(fixture.path());
    let reference = local.add_ref("Agreed");
    let first = local.add_ref("First");
    let second = local.add_ref("Second");
    complete(&local, &reference, "First completion");
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [task, a, b] = sync_task_ids(&local, ["Agreed", "First", "Second"]);
    let path = format!(".engram/tasks/{}.json", task.0);
    let left = sync_file(&local, &path);
    peer.service()
        .work_update_on(
            Some(&reference),
            engram::WorkUpdateInput::Reopen {
                reason: "Another pass".into(),
                idempotency_key: "another-pass".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    let verbs = engram::verbs::AgentVerbs::new(
        project_database_path(&peer.home, &ProjectId(PROJECT.into())),
        ProjectId(PROJECT.into()),
        "second".into(),
        engram::SessionId("second".into()),
        None,
    );
    let now = chrono::Utc::now();
    verbs
        .claim(
            engram::verbs::ClaimInput {
                work_ref: reference.clone(),
                ttl_seconds: None,
                recover: None,
            },
            now,
        )
        .unwrap();
    verbs
        .done(
            engram::DoneInput {
                work_ref: Some(reference),
                summary: Some("Second completion".into()),
                ..Default::default()
            },
            now + chrono::Duration::seconds(1),
        )
        .unwrap();
    if !fast_forward {
        local.work(&["update", &first, "--title", "Local edit"]);
        run_sync(&local, &["--no-push"]);
    }
    peer.work(&["update", &second, "--title", "Peer edit"]);
    run_sync(&peer, &[]);
    let right = sync_file(&peer, &path);
    let seals = [seal(&local, task), seal(&peer, task)];
    let snapshot = test_support::DirSnapshot::capture(fixture.path());

    // Exercise both exact parent files and keeping the marked local
    // identity together with the independently merged summary.
    let cases = if fast_forward {
        &[(false, false), (true, false)][..]
    } else {
        &[(false, false), (true, false), (false, true)][..]
    };
    for &(incoming, keep_merged) in cases {
        let root = test_support::temp_home().unwrap();
        let (resolver, receiver, remote) = restore_hosts(root.path(), &snapshot);
        let before = remote_tip(&remote);
        let prepare = fast_forward && !incoming;
        let options = if prepare { &["--no-push"][..] } else { &[] };
        let refused = plain_sync(&resolver, options);
        assert!(!refused.status.success());
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(
            stderr.contains("code=unsupported_fields field=completion"),
            "{stderr}"
        );
        assert!(stderr.contains(&task.0.to_string()));
        let conflict = conflict_id_from_stderr(&stderr);
        if fast_forward {
            assert!(
                stderr.contains("stage=fast_forward_import_admission"),
                "{stderr}"
            );
            assert!(!stderr.contains("Second completion"));
            assert!(!stderr.contains("First completion"));
            assert_eq!(stderr.contains("--no-push"), prepare);
            assert_eq!(resolver.title(b), "Second");
        }
        let local_tip = sync_head(&resolver);
        let dir = resolver
            .checkout()
            .join(".engram-conflicts")
            .join(&conflict);
        let file = dir.join(&path);
        let mut resume = vec!["--resolve-conflict", &conflict];
        resume.extend_from_slice(options);
        let envelope = dir.join(".engram/project.json");
        let selected = fs::read(&envelope).unwrap();
        serde_json::from_slice::<Value>(&selected).unwrap();
        let admin = resolver.checkout().join(".git/engram-task-sync/conflicts");
        let record = fs::read_dir(admin).unwrap().next().unwrap().unwrap().path();
        let mut state: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(state["comparison"]["shallow"], "");
        let mut winner = if incoming {
            right.clone()
        } else {
            left.clone()
        };
        if incoming && !fast_forward {
            // Reproduce the previous saved comparison. The refusal UUID
            // survived, but neither the validation paths nor the clean
            // worktree file indicated a text conflict for this task.
            state["comparison"]
                .as_object_mut()
                .unwrap()
                .remove("shallow");
            assert_eq!(
                state["comparison"]["unsupported_completion_task"],
                task.0.to_string()
            );
            let paths = state["conflicted_paths"].as_array_mut().unwrap();
            paths.retain(|p| p != &path);
            state["conflicted_path_count"] = paths.len().into();
            fs::write(record, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
            fs::write(&file, &right).unwrap();
            fs::write(
                &envelope,
                b"<<<<<<< local\nprivate envelope\n=======\n>>>>>>> peer\n",
            )
            .unwrap();
            let legacy = plain_sync(&resolver, &resume);
            assert!(!legacy.status.success());
            let reason = String::from_utf8(legacy.stderr).unwrap();
            assert!(reason.contains("edit=.engram/project.json"), "{reason}");
            assert!(reason.contains(&conflict) && reason.contains(&task.0.to_string()));
            assert!(!reason.contains("private envelope"));
            fs::write(&envelope, selected).unwrap();
        } else {
            let marked = fs::read_to_string(&file).unwrap();
            let (prefix, alternatives) = marked.split_once("<<<<<<< local\n").unwrap();
            let (choices, suffix) = alternatives.split_once(">>>>>>> incoming\n").unwrap();
            let (ours, theirs) = choices.split_once("=======\n").unwrap();
            for (alternative, original) in [(ours, &left), (theirs, &right)] {
                let chosen_json = format!("{prefix}{alternative}{suffix}");
                let doc: Value = serde_json::from_str(&chosen_json).unwrap();
                let parent: Value = serde_json::from_slice(original).unwrap();
                for key in ["actor", "completed_at"] {
                    assert_eq!(doc["completion"][key], parent["completion"][key]);
                }
                assert_eq!(doc["completion"]["summary"], "Second completion");
            }
            if keep_merged {
                winner = format!("{prefix}{ours}{suffix}").into_bytes();
            }
            let unresolved = plain_sync(&resolver, &resume);
            assert!(!unresolved.status.success());
            assert!(String::from_utf8_lossy(&unresolved.stderr).contains("Git conflict markers"));
        }
        let comparison = root.path().join("comparison");
        let mut retry_options = vec!["--comparison-dir", comparison.to_str().unwrap()];
        retry_options.extend_from_slice(options);
        let retry = plain_sync(&resolver, &retry_options);
        assert!(!retry.status.success());
        assert_eq!(
            conflict_id_from_stderr(&String::from_utf8_lossy(&retry.stderr)),
            conflict
        );
        let rows: Vec<Value> =
            serde_json::from_slice(&fs::read(comparison.join("git_task_conflicts.json")).unwrap())
                .unwrap();
        if fast_forward {
            assert_eq!(rows.len(), 1);
        }
        let row = rows
            .iter()
            .find(|row| row["task"] == task.0.to_string())
            .unwrap();
        for (key, expected) in [("base", &left), ("local", &left), ("incoming", &right)] {
            assert_eq!(
                serde_json::from_str::<Value>(row[key].as_str().unwrap()).unwrap(),
                serde_json::from_slice::<Value>(expected).unwrap()
            );
        }
        assert_eq!(sync_head(&resolver), local_tip);
        assert_eq!(remote_tip(&remote), before);
        assert_eq!(
            completion(&resolver, task),
            serde_json::from_slice::<Value>(&left).unwrap()["completion"]
        );
        if !incoming {
            // A later shallow checkout must not change a full-history
            // opening or prevent validating an edited completion.
            let shallow = resolver.checkout().join(".git/shallow");
            let base = state["comparison"]["validation_base"].as_str().unwrap();
            fs::write(&shallow, format!("{base}\n")).unwrap();
            let mut mixed: Value = serde_json::from_slice(&left).unwrap();
            mixed["completion"]["actor"] =
                serde_json::from_slice::<Value>(&right).unwrap()["completion"]["actor"].clone();
            fs::write(&file, serde_json::to_vec_pretty(&mixed).unwrap()).unwrap();
            let invalid = plain_sync(&resolver, &resume);
            assert!(!invalid.status.success());
            let reason = String::from_utf8(invalid.stderr).unwrap();
            assert!(
                reason.contains("actor and completion time together"),
                "{reason}"
            );
            assert!(reason.contains(&task.0.to_string()));
            assert_eq!(sync_head(&resolver), local_tip);
            assert_eq!(remote_tip(&remote), before);
            fs::remove_file(shallow).unwrap();
        }
        fs::write(&file, &winner).unwrap();
        let publication = plain_sync(&resolver, &resume);
        assert!(
            publication.status.success(),
            "{}",
            String::from_utf8_lossy(&publication.stderr)
        );
        if prepare {
            assert_eq!(remote_tip(&remote), before);
            assert_ne!(sync_head(&resolver), local_tip);
            run_sync(&resolver, &[]);
        }
        let merged = remote_tip(&remote);
        assert_ne!(merged, before);
        if fast_forward {
            let show = |format: &str, commit: &str| {
                String::from_utf8(data_worktree::git(
                    resolver.checkout(),
                    &identity(&["show", "-s", format, commit]),
                ))
                .unwrap()
                .trim()
                .to_owned()
            };
            assert_eq!(
                show("--format=%P", &merged),
                format!("{local_tip} {before}")
            );
            let tree = show("--format=%T", &merged);
            assert!(show("--format=%B", &merged).ends_with(&format!(
                "Engram-Completion-Fast-Forward-v1: {local_tip} {before} {tree} {}",
                task.0
            )));
            if incoming {
                assert_eq!(tree, show("--format=%T", &before));
            }
        }
        assert_eq!(sync_head(&receiver), before);
        run_sync(&receiver, &[]);
        for (host, seal_before) in [(&resolver, &seals[0]), (&receiver, &seals[1])] {
            assert_eq!(sync_head(host), merged);
            assert_eq!(
                host.title(a),
                if fast_forward { "First" } else { "Local edit" }
            );
            assert_eq!(host.title(b), "Peer edit");
            assert_eq!(sync_file(host, &path), winner);
            assert_eq!(
                completion(host, task),
                serde_json::from_slice::<Value>(&winner).unwrap()["completion"]
            );
            run_sync(host, &[]);
            assert_eq!(sync_head(host), merged);
            assert_eq!(remote_tip(&remote), merged);
            assert_eq!(&seal(host, task), seal_before);
        }
    }
    if fast_forward {
        // Even a choice matching the incoming bytes is fenced if that
        // same task changes again before confirmation.
        let before = sync_head(&local);
        let refused = plain_sync(&local, &[]);
        let conflict = conflict_id_from_stderr(&String::from_utf8_lossy(&refused.stderr));
        let file = local
            .checkout()
            .join(".engram-conflicts")
            .join(&conflict)
            .join(&path);
        fs::write(&file, &right).unwrap();
        // Advance the synthetic data branch with a planning edit. Native
        // work update rejects a title change after completion.
        let incoming = sync_head(&peer);
        peer.git(&["merge", "--ff-only", &incoming]);
        let mut edited: engram::task_sync::TaskDocument = serde_json::from_slice(&right).unwrap();
        edited.title = "Later edit".into();
        let mut bytes = serde_json::to_vec_pretty(&edited).unwrap();
        bytes.push(b'\n');
        fs::write(peer.data().join(&path), bytes).unwrap();
        peer.commit("Edit the chosen task while the comparison is open");
        push(&peer);
        let advanced = remote_tip(&upstream);
        assert_ne!(advanced, incoming);
        let stale = plain_sync(&local, &["--resolve-conflict", &conflict]);
        assert!(!stale.status.success());
        assert!(
            String::from_utf8_lossy(&stale.stderr).contains("stale conflict resolution")
                && String::from_utf8_lossy(&stale.stderr).contains(&path),
            "{stale:?}"
        );
        assert_eq!(sync_head(&local), before);
        assert_eq!(remote_tip(&upstream), advanced);
        assert_eq!(fs::read(file).unwrap(), right);
        assert_eq!(seal(&local, task), seals[0]);
    } else {
        refuse_hidden_ancestry(&local, &peer, &upstream, task);
    }
}

fn refuse_hidden_ancestry(local: &Host, peer: &Host, remote: &Path, task: engram::WorkId) {
    // The path through the peer exposes the old agreed base. The other
    // path makes local an ancestor, but is hidden at conflict opening.
    let left = sync_head(local);
    let right = sync_head(peer);
    local.git(&["fetch", "origin", "engram-data"]);
    let git_text = |args: &[&str]| {
        String::from_utf8(data_worktree::git(local.checkout(), &identity(args)))
            .unwrap()
            .trim()
            .to_owned()
    };
    let tree = format!("{right}^{{tree}}");
    let boundary = git_text(&["commit-tree", &tree, "-p", &left, "-m", "Hidden path"]);
    let incoming = git_text(&[
        "commit-tree",
        &tree,
        "-p",
        &right,
        "-p",
        &boundary,
        "-m",
        "Peer merge",
    ]);
    local.git(&[
        "push",
        "origin",
        &format!("{incoming}:refs/heads/engram-data"),
    ]);
    let shallow = local.checkout().join(".git/shallow");
    fs::write(&shallow, format!("{boundary}\n")).unwrap();
    assert_ne!(git_text(&["merge-base", &left, &incoming]), left);
    let comparison = local.checkout().join("hidden-ancestry-comparison");
    let options = ["--comparison-dir", comparison.to_str().unwrap()];
    let opened = plain_sync(local, &options);
    let reason = String::from_utf8(opened.stderr).unwrap();
    assert!(
        reason.contains("code=unsupported_fields field=completion"),
        "{reason}"
    );
    let conflict = conflict_id_from_stderr(&reason);
    assert!(comparison.join("git_task_conflicts.json").is_file());
    let reused = plain_sync(local, &options);
    assert!(!reused.status.success());
    assert!(
        String::from_utf8_lossy(&reused.stderr)
            .contains("comparison output directory already exists")
    );
    let path = format!(".engram/tasks/{}.json", task.0);
    let file = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict)
        .join(&path);
    for (deepen, winner) in [(false, peer), (true, local)] {
        if deepen {
            fs::remove_file(&shallow).unwrap();
            assert_eq!(git_text(&["merge-base", &left, &incoming]), left);
        }
        let bytes = sync_file(winner, &path);
        fs::write(&file, &bytes).unwrap();
        let refused = plain_sync(local, &["--resolve-conflict", &conflict]);
        assert!(!refused.status.success());
        let reason = String::from_utf8(refused.stderr).unwrap();
        assert!(
            reason.contains("Cannot reproduce the original clean divergent merge"),
            "{reason}"
        );
        assert!(reason.contains(&conflict) && reason.contains(&task.0.to_string()));
        assert!(
            !reason.contains("removal authorization")
                && reason.contains("--abort-conflict")
                && reason.contains("--keep-files")
                && reason.contains("rerun the original sync command with all its options")
                && reason
                    .contains("If you used --comparison-dir, choose a fresh comparison directory"),
            "{reason}"
        );
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert_eq!(sync_head(local), left);
        assert_eq!(remote_tip(remote), incoming);
    }
    let prior = completion(peer, task);
    run_sync(peer, &[]);
    assert_eq!(sync_head(peer), incoming);
    assert_eq!(completion(peer, task), prior);
    assert_eq!(remote_tip(remote), incoming);
}

#[test]
fn explicit_completion_choice_fast_forwards_peer_and_refuses_unchosen_change() {
    choose(false);
}

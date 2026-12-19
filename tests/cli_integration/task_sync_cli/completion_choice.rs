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

struct StoreRead {
    store: SqliteStore,
    project: ProjectId,
}

impl StoreRead {
    fn open(host: &Host) -> Self {
        let project = ProjectId(PROJECT.into());
        let store = SqliteStore::open(project_database_path(&host.home, &project)).unwrap();
        Self { store, project }
    }

    fn title(&self, task: engram::WorkId) -> String {
        self.store.get_work_item(task).unwrap().title
    }

    fn completed_acceptance_and_bindings(&self, task: engram::WorkId) -> (Vec<String>, Vec<Value>) {
        let item = self.store.get_work_item(task).unwrap();
        assert_eq!(item.lifecycle, engram::WorkLifecycle::Completed);
        assert_eq!(item.active_run_id, None);
        let bindings = item
            .acceptance_bindings
            .into_iter()
            .map(|b| serde_json::to_value(b).unwrap())
            .collect();
        (item.acceptance, bindings)
    }

    fn completion(&self, task: engram::WorkId) -> Value {
        let tree = self
            .store
            .export_task_sync_folder(
                &self.project,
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

    fn assert_healthy(&self) {
        assert!(self.store.verify_all().unwrap().is_healthy());
    }
}

/// Open a single `SqliteStore` handle for adjacent read/health checks on `host`
/// and drop it before returning so subsequent CLI calls never contend with it.
fn with_store<R>(host: &Host, f: impl FnOnce(&StoreRead) -> R) -> R {
    let scope = StoreRead::open(host);
    f(&scope)
}

fn completion(host: &Host, task: engram::WorkId) -> Value {
    with_store(host, |read| read.completion(task))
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
    let (task, sibling, held_work_id, held) = if incoming {
        let [task, sibling, held] = sync_task_ids(&local, ["Shared task", "Other", "Held"]);
        (task, sibling, Some(held), Some(held.0.to_string()))
    } else {
        let [task, sibling] = sync_task_ids(&local, ["Shared task", "Other"]);
        (task, sibling, None, None)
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
        with_store(&receiver, |read| {
            assert_eq!(read.completion(task), chosen["completion"]);
            assert_eq!(read.title(sibling), "Receiver edit");
        });
        assert_eq!(sync_task_file(&receiver, sibling)["title"], "Receiver edit");
        assert_eq!(seal(&receiver, task), seals[1]);
        run_sync(&receiver, &[]);
        assert_eq!(remote_tip(&upstream), combined);
    }
    run_sync(&peer, &[]);
    for (is_losing, host, original) in
        [(incoming, &local, &seals[0]), (!incoming, &peer, &seals[1])]
    {
        with_store(host, |read| {
            if let Some(held_id) = held_work_id {
                assert_eq!(read.title(held_id), "Held on peer");
            }
            assert_eq!(read.completion(task), chosen["completion"]);
            assert_eq!(read.title(sibling), "Independent");
        });
        run_sync(host, &[]);
        assert_eq!(sync_head(host), merged);
        assert_eq!(remote_tip(&remote), merged);
        with_store(host, |read| {
            assert_eq!(read.completion(task), chosen["completion"]);
            if is_losing {
                read.assert_healthy();
            }
        });
        assert_eq!(&seal(host, task), original);
    }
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
    with_store(&receiver, |read| {
        assert_eq!(&read.completion(task), winner);
        assert_eq!(read.title(task), "Resolved title");
    });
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
        let expected_a = if fast_forward { "First" } else { "Local edit" };
        let expected_done: Value = serde_json::from_slice(&winner).unwrap();
        for (host, seal_before) in [(&resolver, &seals[0]), (&receiver, &seals[1])] {
            assert_eq!(sync_head(host), merged);
            assert_eq!(sync_file(host, &path), winner);
            with_store(host, |read| {
                assert_eq!(read.title(a), expected_a);
                assert_eq!(read.title(b), "Peer edit");
                assert_eq!(read.completion(task), expected_done["completion"]);
            });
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

fn assert_repeat_sync_is_noop(host: &Host, extra: &[&str]) {
    let tip_before = sync_head(host);
    let mut args = vec!["--json"];
    args.extend_from_slice(extra);
    let out = plain_sync(host, &args);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    let receipt: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(receipt["local_head"], tip_before, "{receipt}");
    assert_eq!(receipt["remote_head"], tip_before, "{receipt}");
    assert_eq!(receipt["pushed"], false, "{receipt}");
    assert_eq!(sync_head(host), tip_before);
}

fn commit_task_overrides_to_remote_ref(
    host: &Host,
    remote_name: &str,
    force: bool,
    parent: &str,
    overrides: &[(engram::WorkId, &Value)],
    message: &str,
) -> String {
    let git_env = |args: &[&str]| {
        String::from_utf8(data_worktree::git(host.checkout(), &identity(args)))
            .unwrap()
            .trim()
            .to_owned()
    };
    let tmp_index = host
        .checkout()
        .join(format!(".git/tmp-test-index-{}", uuid::Uuid::now_v7()));
    let run_idx = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(host.checkout())
            .env("GIT_INDEX_FILE", &tmp_index)
            .args(identity(args));
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_idx(&["read-tree", parent]);
    for &(id, doc) in overrides {
        let mut bytes = serde_json::from_value::<engram::task_sync::TaskDocument>(doc.clone())
            .ok()
            .and_then(|task| serde_json::to_vec_pretty(&task).ok())
            .unwrap_or_else(|| serde_json::to_vec_pretty(doc).unwrap());
        bytes.push(b'\n');
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(host.checkout())
            .args(identity(&["hash-object", "-w", "--stdin"]))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        {
            use std::io::Write as _;
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git hash-object --stdin failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        run_idx(&[
            "update-index",
            "--cacheinfo",
            &format!("100644,{oid},.engram/tasks/{}.json", id.0),
        ]);
    }
    let tree = run_idx(&["write-tree"]);
    let _ = fs::remove_file(&tmp_index);
    let commit = git_env(&["commit-tree", &tree, "-p", parent, "-m", message]);
    let refspec = format!("{commit}:refs/heads/engram-data");
    if force {
        host.git(&["push", "--force", remote_name, &refspec]);
    } else {
        host.git(&["push", remote_name, &refspec]);
    }
    commit
}

fn commit_task_overrides_to_remote(
    host: &Host,
    parent: &str,
    overrides: &[(engram::WorkId, &Value)],
    message: &str,
) -> String {
    commit_task_overrides_to_remote_ref(host, "origin", false, parent, overrides, message)
}

#[test]
fn completed_task_acceptance_one_sided_strict_merge_identifies_task_and_resolves() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let completed_ref = local.add_ref("Completed criteria target");
    let unrelated_ref = local.add_ref("Unrelated comparison task");
    let independent_ref = local.add_ref("Independent sibling task");
    let local_only_done_ref = local.add_ref("Local only completed task");
    local.work(&[
        "update",
        &completed_ref,
        "--accept",
        "Original sealed criterion",
    ]);
    local.work(&[
        "update",
        &local_only_done_ref,
        "--accept",
        "Open criterion before local completion",
    ]);
    local.work(&["claim", &completed_ref]);
    local.work(&["note", &completed_ref, "Original local evidence note"]);
    local.work(&["done", &completed_ref, "Original local completion summary"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [
        completed_id,
        unrelated_id,
        independent_id,
        local_only_done_id,
    ] = sync_task_ids(
        &local,
        [
            "Completed criteria target",
            "Unrelated comparison task",
            "Independent sibling task",
            "Local only completed task",
        ],
    );
    let local_seal_before = seal(&local, completed_id);
    let local_doc_before = sync_task_file(&local, completed_id);

    // Local edits the independent task AND completes `local_only_done_ref`
    // locally with an edited criterion (so the clean merge keeps it unchanged
    // locally even though the two parents differ). Peer edits the unrelated
    // task with a prerequisite (so unrelated enters comparison_inputs while Git
    // merges cleanly) and remote receives a one-sided acceptance + binding edit
    // on the already-completed task (base == local != incoming, so absent from
    // comparison_inputs!).
    local.work(&[
        "update",
        &independent_ref,
        "--title",
        "Independent local update",
    ]);
    local.work(&[
        "update",
        &local_only_done_ref,
        "--accept",
        "Local only completed criterion",
    ]);
    local.work(&["claim", &local_only_done_ref]);
    local.work(&["done", &local_only_done_ref, "Completed only on local"]);
    peer.work(&[
        "update",
        &unrelated_ref,
        "--title",
        "Secret peer unrelated title",
    ]);
    run_sync(&peer, &[]);
    let peer_tip = sync_head(&peer);
    let mut peer_unrelated = sync_task_file(&peer, unrelated_id);
    peer_unrelated["prerequisites"] = serde_json::json!([independent_id.0]);
    let mut peer_completed = sync_task_file(&peer, completed_id);
    peer_completed["acceptance"] =
        serde_json::json!(["Original sealed criterion", "Peer secret added criterion"]);
    peer_completed["acceptance_bindings"] = serde_json::json!([
        {
            "criterion": 2,
            "requirement": {
                "check_kind": "test"
            }
        }
    ]);
    commit_task_overrides_to_remote(
        &peer,
        &peer_tip,
        &[
            (unrelated_id, &peer_unrelated),
            (completed_id, &peer_completed),
        ],
        "Peer one-sided completed acceptance+binding edit and unrelated comparison row",
    );
    let remote_before = remote_tip(&remote);
    let peer_doc_before = peer_completed.clone();

    // Capture a pre-strict-sync snapshot so each variant runs strict sync in
    // its own restored store (strict sync binds its owner store path).
    let pre_sync_snapshot = test_support::DirSnapshot::capture(fixture.path());

    // Strict sync opens the conflict, reports exact task ID + conflict ID +
    // typed reason + supported resume action without exposing unrelated content.
    let refused = plain_sync(&local, &["--require-full-apply", "--json"]);
    let stdout = String::from_utf8(refused.stdout).unwrap();
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(!refused.status.success(), "{stderr}");
    assert_eq!(remote_tip(&remote), remote_before);
    assert_eq!(seal(&local, completed_id), local_seal_before);
    let status: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("expected strict JSON status on stdout: {e}; stdout={stdout:?}; stderr={stderr:?}")
    });
    assert_eq!(status["push_attempts"], 0, "{status}");
    assert_eq!(status["pushed"], false, "{status}");
    assert!(
        stderr.contains(&format!("task={}", completed_id.0)),
        "stderr must report exact refused task UUID:\n{stderr}"
    );
    assert!(
        stderr.contains("code=completed_acceptance_conflict"),
        "stderr must report typed completed_acceptance_conflict:\n{stderr}"
    );
    assert!(
        stderr.contains("field=acceptance,acceptance_bindings"),
        "stderr must report exact changed fields:\n{stderr}"
    );
    assert!(
        stderr.contains("next=--resolve-conflict"),
        "stderr must report supported resume action:\n{stderr}"
    );
    let conflict_id = conflict_id_from_stderr(&stderr);
    assert!(uuid::Uuid::parse_str(&conflict_id).is_ok(), "{stderr}");
    for secret in [
        unrelated_id.0.to_string().as_str(),
        independent_id.0.to_string().as_str(),
        "Secret peer unrelated title",
        "Peer secret added criterion",
        "Original local completion summary",
        "Original local evidence note",
    ] {
        assert!(
            !stderr.contains(secret) && !stdout.contains(secret),
            "must not leak unrelated/private content `{secret}`:\nstderr={stderr}\nstdout={stdout}"
        );
    }

    // Comparison directory includes ONLY the actual refused completed task
    // (including its one-sided edit where base == local != incoming), not the
    // unrelated comparison row.
    let cmp_dir = fixture.path().join("private-comparison");
    let cmp_out = plain_sync(
        &local,
        &[
            "--require-full-apply",
            "--comparison-dir",
            cmp_dir.to_str().unwrap(),
        ],
    );
    assert!(!cmp_out.status.success());
    let rows: Vec<Value> =
        serde_json::from_slice(&fs::read(cmp_dir.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["task"], completed_id.0.to_string());
    assert_eq!(rows[0]["reason"], "completed_acceptance_conflict");
    assert_eq!(rows[0]["field"], "acceptance,acceptance_bindings");
    assert_eq!(rows[0]["base"], rows[0]["local"]);
    assert_ne!(rows[0]["local"], rows[0]["incoming"]);

    // Redisplay of the saved conflict on the current CLI must still identify
    // ONLY the actually-refused task ID without exposing unrelated content or
    // misattributing the local-only completed task.
    let redisplay = plain_sync(&local, &["--require-full-apply", "--json"]);
    let r_err = String::from_utf8(redisplay.stderr).unwrap();
    assert!(
        !redisplay.status.success(),
        "saved-conflict redisplay: {r_err}"
    );
    assert!(
        r_err.contains(&format!("task={}", completed_id.0))
            && r_err.contains(&format!("conflict_id={conflict_id}"))
            && r_err.contains("code=completed_acceptance_conflict")
            && !r_err.contains(&unrelated_id.0.to_string())
            && !r_err.contains(&local_only_done_id.0.to_string()),
        "saved conflict redisplay failed:\n{r_err}"
    );

    // Resolve one choice on an already-opened conflict -> peer sync ->
    // single read-scope verification per host -> unchanged repeat sync.
    let settle_opened_choice =
        |label: &str, local: &Host, peer: &Host, remote: &Path, cid: &str, chosen_doc: &Value| {
            write_conflict_task(local, cid, completed_id, chosen_doc);

            let resolved = plain_sync(
                local,
                &["--require-full-apply", "--json", "--resolve-conflict", cid],
            );
            let r_out = String::from_utf8(resolved.stdout).unwrap();
            let r_err = String::from_utf8(resolved.stderr).unwrap();
            assert!(
                resolved.status.success(),
                "{label}: resolve failed:\nstdout={r_out}\nstderr={r_err}"
            );
            let merged_head = sync_head(local);
            assert_eq!(remote_tip(remote), merged_head, "{label}");
            assert_eq!(seal(local, completed_id), local_seal_before, "{label}");

            // Peer syncs via real CLI and converges on the chosen criteria &
            // bindings without reopening the task.
            let peer_synced = plain_sync(peer, &["--require-full-apply", "--json"]);
            let p_err = String::from_utf8(peer_synced.stderr).unwrap();
            assert!(
                peer_synced.status.success(),
                "{label}: peer sync failed:\n{p_err}"
            );
            assert_eq!(sync_head(peer), merged_head, "{label}");

            let expected_acc: Vec<String> =
                serde_json::from_value(chosen_doc["acceptance"].clone()).unwrap();
            let expected_bindings: Vec<Value> =
                serde_json::from_value(chosen_doc["acceptance_bindings"].clone()).unwrap();
            for host in [local, peer] {
                with_store(host, |read| {
                    assert_eq!(
                        read.title(independent_id),
                        "Independent local update",
                        "{label}"
                    );
                    let (acc, bindings) = read.completed_acceptance_and_bindings(completed_id);
                    assert_eq!(acc, expected_acc, "{label}");
                    assert_eq!(bindings, expected_bindings, "{label}");
                    read.assert_healthy();
                });
                assert_repeat_sync_is_noop(host, &["--require-full-apply"]);
            }
        };

    // 1. Local choice reuses the conflict already opened and verified above.
    settle_opened_choice(
        "local",
        &local,
        &peer,
        &remote,
        &conflict_id,
        &local_doc_before,
    );

    // 2. Peer choice and 3. Reconciled choice each restore the pre-sync
    // snapshot, open their own conflict, and settle through the same flow.
    let mut reconciled_doc = local_doc_before.clone();
    reconciled_doc["acceptance"] = serde_json::json!([
        "Original sealed criterion",
        "Reconciled criterion combining local and peer"
    ]);
    reconciled_doc["acceptance_bindings"] = serde_json::json!([
        {
            "criterion": 2,
            "requirement": {
                "check_kind": "lint"
            }
        }
    ]);
    for (label, chosen_doc) in [("peer", &peer_doc_before), ("reconciled", &reconciled_doc)] {
        let dir = test_support::temp_home().unwrap();
        let (local, peer, remote) = restore_hosts(dir.path(), &pre_sync_snapshot);
        let opened = plain_sync(&local, &["--require-full-apply", "--json"]);
        let o_err = String::from_utf8(opened.stderr).unwrap();
        assert!(!opened.status.success(), "{label}: {o_err}");
        let cid = conflict_id_from_stderr(&o_err);
        settle_opened_choice(label, &local, &peer, &remote, &cid, chosen_doc);
    }
}

fn verify_fast_forward_bindings_only_refusal_resolves_and_syncs(
    local: &Host,
    peer: &Host,
    target_id: engram::WorkId,
    local_seal_before: &[u8],
) {
    let peer_tip = sync_head(peer);
    let mut peer_bindings_doc = sync_task_file(peer, target_id);
    peer_bindings_doc["acceptance_bindings"] = serde_json::json!([
        {
            "criterion": 1,
            "requirement": {
                "check_kind": "test"
            }
        }
    ]);
    commit_task_overrides_to_remote(
        peer,
        &peer_tip,
        &[(target_id, &peer_bindings_doc)],
        "Peer bindings-only change on completed task",
    );
    let ff_refused = plain_sync(local, &["--require-full-apply", "--json"]);
    let ff_err = String::from_utf8(ff_refused.stderr).unwrap();
    assert!(!ff_refused.status.success(), "{ff_err}");
    assert!(
        ff_err.contains(&format!("task={}", target_id.0))
            && ff_err.contains("stage=fast_forward_import_admission")
            && ff_err.contains("code=completed_acceptance_conflict")
            && ff_err.contains("field=acceptance_bindings")
            && ff_err.contains("next=--resolve-conflict"),
        "expected fast-forward bindings-only refusal:\n{ff_err}"
    );
    let ff_conflict = conflict_id_from_stderr(&ff_err);
    // Accept peer's bindings-only edit via existing resolve/resume.
    let ff_resolved = plain_sync(
        local,
        &[
            "--require-full-apply",
            "--json",
            "--resolve-conflict",
            &ff_conflict,
        ],
    );
    assert!(
        ff_resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&ff_resolved.stderr)
    );
    assert_eq!(seal(local, target_id), local_seal_before);
    run_sync(peer, &["--require-full-apply"]);
    for host in [local, peer] {
        with_store(host, |read| {
            let (_, bindings) = read.completed_acceptance_and_bindings(target_id);
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0]["requirement"]["check_kind"], "test");
            read.assert_healthy();
        });
        assert_repeat_sync_is_noop(host, &["--require-full-apply"]);
    }
}

fn verify_competing_completed_criteria_text_conflict_reconciles_and_preserves_seals(
    local: &Host,
    peer: &Host,
    remote: &Path,
) {
    let competing_ref = local.add_ref("Competing completed criteria task");
    local.work(&[
        "update",
        &competing_ref,
        "--accept",
        "Shared base criterion",
    ]);
    run_sync(local, &[]);
    run_sync(peer, &[]);
    let competing_id = sync_task_id(local, "Competing completed criteria task");
    local.work(&[
        "update",
        &competing_ref,
        "--accept",
        "Local competing criterion",
    ]);
    peer.work(&[
        "update",
        &competing_ref,
        "--accept",
        "Peer competing criterion",
    ]);
    let now = chrono::Utc::now();
    for (host, actor, seconds) in [(local, "first", 0), (peer, "second", 1)] {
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
                    work_ref: competing_ref.clone(),
                    ttl_seconds: None,
                    recover: None,
                },
                now,
            )
            .unwrap();
        verbs
            .done(
                engram::DoneInput {
                    work_ref: Some(competing_ref.clone()),
                    summary: Some("Completed with competing criteria".into()),
                    ..Default::default()
                },
                now + chrono::Duration::seconds(seconds),
            )
            .unwrap();
    }
    let competing_seals = [seal(local, competing_id), seal(peer, competing_id)];
    run_sync(peer, &[]);

    let text_conflict = plain_sync(local, &[]);
    let tc_err = String::from_utf8(text_conflict.stderr).unwrap();
    assert!(!text_conflict.status.success(), "{tc_err}");
    assert!(tc_err.contains("merge has conflicts"), "{tc_err}");
    let tc_id = conflict_id_from_stderr(&tc_err);
    let mut reconciled = sync_task_file(peer, competing_id);
    reconciled["acceptance"] =
        serde_json::json!(["Local competing criterion", "Peer competing criterion"]);
    let conflict_root = local
        .checkout()
        .join(".engram-conflicts")
        .join(&tc_id)
        .join(".engram");
    fs::write(
        conflict_root.join("project.json"),
        sync_file(local, ".engram/project.json"),
    )
    .unwrap();
    write_conflict_task(local, &tc_id, competing_id, &reconciled);
    let tc_resolved = plain_sync(local, &["--resolve-conflict", &tc_id]);
    assert!(
        tc_resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&tc_resolved.stderr)
    );
    assert_eq!(remote_tip(remote), sync_head(local));
    assert_eq!(seal(local, competing_id), competing_seals[0]);
    run_sync(peer, &[]);
    assert_eq!(seal(peer, competing_id), competing_seals[1]);
    for host in [local, peer] {
        with_store(host, |read| {
            let (acc, _) = read.completed_acceptance_and_bindings(competing_id);
            assert_eq!(
                acc,
                vec!["Local competing criterion", "Peer competing criterion"]
            );
            read.assert_healthy();
        });
        assert_repeat_sync_is_noop(host, &[]);
    }
}

#[test]
fn completed_task_acceptance_competing_and_bindings_only_resolve_through_existing_path() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let target_ref = local.add_ref("Completed bindings and competing target");
    local.work(&["update", &target_ref, "--accept", "Initial criterion A"]);
    complete(&local, &target_ref, "Initial completion");
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let target_id = sync_task_id(&local, "Completed bindings and competing target");
    let local_seal_before = seal(&local, target_id);

    verify_fast_forward_bindings_only_refusal_resolves_and_syncs(
        &local,
        &peer,
        target_id,
        &local_seal_before,
    );
    verify_competing_completed_criteria_text_conflict_reconciles_and_preserves_seals(
        &local, &peer, &remote,
    );
}

fn assert_mixed_redisplay(host: &Host, comp_id: engram::WorkId, acc_id: engram::WorkId) {
    let res = plain_sync(host, &["--require-full-apply", "--json"]);
    let err = String::from_utf8(res.stderr).unwrap();
    assert!(
        !res.status.success()
            && err.contains(&format!("task={}", comp_id.0))
            && err.contains("field=completion")
            && err.contains(&format!(
                "additional_tasks={}(completed_acceptance_conflict:acceptance_bindings)",
                acc_id.0
            )),
        "mixed redisplay failed:\n{err}"
    );
}

fn assert_fast_forward_redisplay(host: &Host, task_id: engram::WorkId) {
    let res = plain_sync(host, &["--require-full-apply", "--json"]);
    let err = String::from_utf8(res.stderr).unwrap();
    assert!(
        !res.status.success()
            && err.contains(&format!("task={}", task_id.0))
            && err.contains("stage=fast_forward_import_admission")
            && err.contains("code=unsupported_fields,completed_acceptance_conflict")
            && err.contains("field=completion,acceptance "),
        "fast-forward redisplay failed:\n{err}"
    );
}

fn write_conflict_task(host: &Host, cid: &str, id: engram::WorkId, doc: &Value) {
    let mut bytes = serde_json::to_vec_pretty(doc).unwrap();
    bytes.push(b'\n');
    fs::write(
        host.checkout()
            .join(".engram-conflicts")
            .join(cid)
            .join(".engram/tasks")
            .join(format!("{}.json", id.0)),
        bytes,
    )
    .unwrap();
}

fn verify_offline_catchup_across_verified_acceptance_chain(
    local: &Host,
    laggard: &Host,
    chain_id: engram::WorkId,
    local_chain_seal: &[u8],
) {
    // Resolve A -> B then B -> C on local while laggard stays at A, then
    // laggard catches up directly from A to C in one real CLI strict sync
    // without manual re-resolution.
    for (step_label, next_criterion) in
        [("step1", "Chain criteria B"), ("step2", "Chain criteria C")]
    {
        let tip = sync_head(local);
        let mut peer_edit = sync_task_file(local, chain_id);
        peer_edit["acceptance"] = serde_json::json!([next_criterion]);
        commit_task_overrides_to_remote(
            local,
            &tip,
            &[(chain_id, &peer_edit)],
            &format!("Chain {step_label}"),
        );
        let refused = plain_sync(local, &["--require-full-apply", "--json"]);
        let err = String::from_utf8(refused.stderr).unwrap();
        assert!(!refused.status.success(), "{step_label}: {err}");
        let cid = conflict_id_from_stderr(&err);
        let resolved = plain_sync(
            local,
            &["--require-full-apply", "--json", "--resolve-conflict", &cid],
        );
        assert!(
            resolved.status.success(),
            "{step_label}: {}",
            String::from_utf8_lossy(&resolved.stderr)
        );
    }
    let catchup = plain_sync(laggard, &["--require-full-apply", "--json"]);
    assert!(
        catchup.status.success(),
        "laggard catch-up A->B->C failed: {}",
        String::from_utf8_lossy(&catchup.stderr)
    );
    with_store(laggard, |read| {
        let (laggard_acc, _) = read.completed_acceptance_and_bindings(chain_id);
        assert_eq!(laggard_acc, vec!["Chain criteria C"]);
        read.assert_healthy();
    });
    assert_eq!(seal(local, chain_id), local_chain_seal);
}

fn verify_non_acceptance_kind_conflict_ignores_verified_acceptance_chain(
    local: &Host,
    kind_observer: &Host,
    chain_id: engram::WorkId,
    kind_id: engram::WorkId,
    kind_ref: &str,
) {
    // New-build non-acceptance validation conflict (`kind` change on
    // `kind_id`) alongside the already-verified acceptance chain on `chain_id`
    // (`kind_observer` is still at A so it sees verified A->C on `chain_id`
    // AND unsupported `kind` change on `kind_id`): opening and redisplay must
    // NOT misattribute `chain_id` or hide `kind_id`.
    let tip = sync_head(local);
    let mut bad_kind = sync_task_file(local, kind_id);
    bad_kind["kind"] = serde_json::json!("bug");
    commit_task_overrides_to_remote(
        local,
        &tip,
        &[(kind_id, &bad_kind)],
        "Unsupported kind edit after verified acceptance chain",
    );
    kind_observer.work(&["update", kind_ref, "--label", "observer-tag"]);
    let kind_refused = plain_sync(kind_observer, &["--require-full-apply", "--json"]);
    let kind_err = String::from_utf8(kind_refused.stderr).unwrap();
    assert!(!kind_refused.status.success(), "{kind_err}");
    assert!(
        !kind_err.contains(&chain_id.0.to_string())
            && !kind_err.contains("completed_acceptance_conflict")
            && kind_err.contains(&kind_id.0.to_string()),
        "verified acceptance task must not be misattributed on opening:\n{kind_err}"
    );
    let kind_redisplay = plain_sync(kind_observer, &["--require-full-apply", "--json"]);
    let kind_r_err = String::from_utf8(kind_redisplay.stderr).unwrap();
    assert!(!kind_redisplay.status.success(), "{kind_r_err}");
    assert!(
        !kind_r_err.contains(&chain_id.0.to_string())
            && !kind_r_err.contains("completed_acceptance_conflict")
            && kind_r_err.contains(&kind_id.0.to_string()),
        "redisplay of non-acceptance validation conflict misattributed verified acceptance task:\n{kind_r_err}"
    );
}

fn verify_unmarked_revert_of_verified_acceptance_chain_is_refused(
    local: &Host,
    remote: &Path,
    revert_observer: &Host,
    laggard: &Host,
    chain_id: engram::WorkId,
    kind_id: engram::WorkId,
) {
    // Superseded choice during catch-up (A -> B -> C -> unmarked B): an
    // unmarked commit reverting `chain_id` from C back to B must be refused by
    // `revert_observer` (still at A) just as by `laggard` (at C) — never
    // treating the older A->B marker as authorizing the later unmarked edit.
    let mut restored_kind = sync_task_file(local, kind_id);
    restored_kind["kind"] = serde_json::json!("task");
    let mut unmarked_revert = sync_task_file(local, chain_id);
    unmarked_revert["acceptance"] = serde_json::json!(["Chain criteria B"]);
    commit_task_overrides_to_remote(
        local,
        &remote_tip(remote),
        &[(kind_id, &restored_kind), (chain_id, &unmarked_revert)],
        "Unmarked revert from C back to previously chosen B",
    );
    for (label, observer) in [("at_A", revert_observer), ("at_C", laggard)] {
        let rev_refused = plain_sync(observer, &["--require-full-apply", "--json"]);
        let rev_err = String::from_utf8(rev_refused.stderr).unwrap();
        assert!(
            !rev_refused.status.success(),
            "{label}: unmarked revert C->B must be refused"
        );
        assert!(
            rev_err.contains(&format!("task={}", chain_id.0))
                && rev_err.contains("code=completed_acceptance_conflict"),
            "{label}: expected completed_acceptance_conflict on unmarked revert:\n{rev_err}"
        );
    }
}

#[test]
fn completed_task_acceptance_chain_catchup_and_revert_guards() {
    let fixture = test_support::temp_home().unwrap();
    let (local, laggard, remote) = new_hosts(fixture.path());
    let kind_observer = Host::new(fixture.path(), "kind-observer");
    let revert_observer = Host::new(fixture.path(), "revert-observer");
    for extra in [&kind_observer, &revert_observer] {
        extra.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }

    let chain_ref = local.add_ref("Multi-step chain target");
    let kind_ref = local.add_ref("Unsupported kind target");
    local.work(&["update", &chain_ref, "--accept", "Chain criteria A"]);
    local.work(&["claim", &chain_ref]);
    local.work(&["done", &chain_ref, "Chain completed"]);
    publish_seed(&local, &laggard, false);
    for extra in [&kind_observer, &revert_observer] {
        extra.merge_from(&local);
        extra.receipt("import", &["--empty-basis"]);
    }
    for host in [&local, &laggard, &kind_observer, &revert_observer] {
        start_at_confirmed_head(host);
    }
    let [chain_id, kind_id] = sync_task_ids(
        &local,
        ["Multi-step chain target", "Unsupported kind target"],
    );
    let local_chain_seal = seal(&local, chain_id);

    verify_offline_catchup_across_verified_acceptance_chain(
        &local,
        &laggard,
        chain_id,
        &local_chain_seal,
    );
    verify_non_acceptance_kind_conflict_ignores_verified_acceptance_chain(
        &local,
        &kind_observer,
        chain_id,
        kind_id,
        &kind_ref,
    );
    verify_unmarked_revert_of_verified_acceptance_chain_is_refused(
        &local,
        &remote,
        &revert_observer,
        &laggard,
        chain_id,
        kind_id,
    );
}

fn verify_divergent_completion_and_acceptance_bindings_resolve_together(
    fixture_root: &Path,
    local: &Host,
    refs: (&str, &str),
    ids: (engram::WorkId, engram::WorkId),
    now: chrono::DateTime<chrono::Utc>,
) {
    let (mixed_comp_ref, divergent_ref) = refs;
    let (mixed_comp_id, mixed_acc_id) = ids;
    // Mixed candidate refusing BOTH one task's completion identity AND another
    // completed task's acceptance_bindings in a single divergent merge:
    // opening identifies BOTH with per-task code/field, one resolve+resume
    // settles BOTH with both markers, and local converges cleanly.
    let verbs = engram::verbs::AgentVerbs::new(
        project_database_path(&local.home, &ProjectId(PROJECT.into())),
        ProjectId(PROJECT.into()),
        "first".into(),
        engram::SessionId("first".into()),
        None,
    );
    verbs
        .claim(
            engram::verbs::ClaimInput {
                work_ref: mixed_comp_ref.to_owned(),
                ttl_seconds: None,
                recover: None,
            },
            now,
        )
        .unwrap();
    let done_receipt = verbs
        .done(
            engram::DoneInput {
                work_ref: Some(mixed_comp_ref.to_owned()),
                summary: Some("Mixed competing completion".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    assert!(!done_receipt.owed, "{:?}", done_receipt.value);
    let mixed_acc_seal_local = seal(local, mixed_acc_id);
    run_sync(local, &[]);
    let local_tip = sync_head(local);
    let mut peer_comp_doc = sync_task_file(local, mixed_comp_id);
    peer_comp_doc["completion"]["actor"]["actor_id"] = serde_json::json!("second");
    peer_comp_doc["completion"]["completed_at"] =
        serde_json::json!((now + chrono::Duration::seconds(1)).to_rfc3339());
    let mut peer_acc_doc = sync_task_file(local, mixed_acc_id);
    peer_acc_doc["acceptance_bindings"] = serde_json::json!([
        {
            "criterion": 1,
            "requirement": {
                "check_kind": "test"
            }
        }
    ]);
    local.work(&["update", divergent_ref, "--title", "Local divergent edit"]);
    commit_task_overrides_to_remote(
        local,
        &local_tip,
        &[
            (mixed_comp_id, &peer_comp_doc),
            (mixed_acc_id, &peer_acc_doc),
        ],
        "Mixed completion + completed acceptance_bindings refusal",
    );
    let mixed_cmp_dir = fixture_root.join("mixed-cmp");
    let mixed_refused = plain_sync(
        local,
        &[
            "--require-full-apply",
            "--json",
            "--comparison-dir",
            mixed_cmp_dir.to_str().unwrap(),
        ],
    );
    let mixed_err = String::from_utf8(mixed_refused.stderr).unwrap();
    assert!(!mixed_refused.status.success(), "{mixed_err}");
    assert!(
        mixed_err.contains(&format!("task={}", mixed_comp_id.0))
            && mixed_err.contains("field=completion")
            && mixed_err.contains(&format!(
                "additional_tasks={}(completed_acceptance_conflict:acceptance_bindings)",
                mixed_acc_id.0
            )),
        "mixed refusal must report both completion and acceptance_bindings tasks with exact codes/fields:\n{mixed_err}"
    );
    let mixed_cid = conflict_id_from_stderr(&mixed_err);
    let mixed_rows: Vec<Value> =
        serde_json::from_slice(&fs::read(mixed_cmp_dir.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    let comp_row = mixed_rows
        .iter()
        .find(|r| r["task"] == mixed_comp_id.0.to_string())
        .expect("completion task row missing");
    assert_eq!(
        (comp_row["reason"].as_str(), comp_row["field"].as_str()),
        (Some("unsupported_fields"), Some("completion"))
    );
    let acc_row = mixed_rows
        .iter()
        .find(|r| r["task"] == mixed_acc_id.0.to_string())
        .expect("acceptance task row missing");
    assert_eq!(
        (acc_row["reason"].as_str(), acc_row["field"].as_str()),
        (
            Some("completed_acceptance_conflict"),
            Some("acceptance_bindings")
        )
    );

    // Saved-conflict redisplay must preserve both tasks and fields.
    assert_mixed_redisplay(local, mixed_comp_id, mixed_acc_id);

    // Resolve BOTH in one pass: select peer's completion on `mixed_comp_id`
    // and peer's bindings on `mixed_acc_id` inside the isolated conflict dir.
    write_conflict_task(local, &mixed_cid, mixed_comp_id, &peer_comp_doc);
    write_conflict_task(local, &mixed_cid, mixed_acc_id, &peer_acc_doc);
    let mixed_resolved = plain_sync(
        local,
        &[
            "--require-full-apply",
            "--json",
            "--resolve-conflict",
            &mixed_cid,
        ],
    );
    assert!(
        mixed_resolved.status.success(),
        "mixed resolve failed: {}",
        String::from_utf8_lossy(&mixed_resolved.stderr)
    );
    assert_eq!(seal(local, mixed_acc_id), mixed_acc_seal_local);
    with_store(local, |read| {
        let (_, local_mixed_bindings) = read.completed_acceptance_and_bindings(mixed_acc_id);
        assert_eq!(local_mixed_bindings.len(), 1);
        assert_eq!(local_mixed_bindings[0]["requirement"]["check_kind"], "test");
        read.assert_healthy();
    });
    assert_repeat_sync_is_noop(local, &["--require-full-apply"]);
}

fn verify_same_task_fast_forward_completion_and_acceptance_resolve_together(
    local: &Host,
    mixed_comp_id: engram::WorkId,
    now: chrono::DateTime<chrono::Utc>,
) {
    // Same-task mixed Completion + Acceptance on strict fast-forward: remote
    // changes BOTH completion identity AND acceptance criteria on
    // `mixed_comp_id` in one fast-forward commit. Strict sync must open the
    // conflict naming both fields, and one resolve+resume applying peer's
    // completion with reconciled criteria must succeed.
    let tip_after_mixed = sync_head(local);
    let same_task_seal_local = seal(local, mixed_comp_id);
    let mut same_task_incoming = sync_task_file(local, mixed_comp_id);
    same_task_incoming["completion"]["actor"]["actor_id"] = serde_json::json!("third");
    same_task_incoming["completion"]["completed_at"] =
        serde_json::json!((now + chrono::Duration::seconds(5)).to_rfc3339());
    same_task_incoming["acceptance"] = serde_json::json!(["Same-task incoming criterion"]);
    commit_task_overrides_to_remote(
        local,
        &tip_after_mixed,
        &[(mixed_comp_id, &same_task_incoming)],
        "Same-task completion + acceptance fast-forward refusal",
    );
    let same_refused = plain_sync(local, &["--require-full-apply", "--json"]);
    let same_err = String::from_utf8(same_refused.stderr).unwrap();
    assert!(!same_refused.status.success(), "{same_err}");
    assert!(
        same_err.contains(&format!("task={}", mixed_comp_id.0))
            && same_err.contains("stage=fast_forward_import_admission")
            && same_err.contains("code=unsupported_fields,completed_acceptance_conflict")
            && same_err.contains("field=completion,acceptance ")
            && same_err.contains("next=--resolve-conflict"),
        "same-task mixed refusal must report both completion and acceptance:\n{same_err}"
    );
    let same_cid = conflict_id_from_stderr(&same_err);
    assert_fast_forward_redisplay(local, mixed_comp_id);
    let mut same_reconciled = same_task_incoming.clone();
    same_reconciled["acceptance"] = serde_json::json!(["Same-task reconciled criterion"]);
    write_conflict_task(local, &same_cid, mixed_comp_id, &same_reconciled);
    let same_resolved = plain_sync(
        local,
        &[
            "--require-full-apply",
            "--json",
            "--resolve-conflict",
            &same_cid,
        ],
    );
    assert!(
        same_resolved.status.success(),
        "same-task mixed resolve failed: {}",
        String::from_utf8_lossy(&same_resolved.stderr)
    );
    assert_eq!(seal(local, mixed_comp_id), same_task_seal_local);
    with_store(local, |read| {
        let (same_acc, _) = read.completed_acceptance_and_bindings(mixed_comp_id);
        assert_eq!(same_acc, vec!["Same-task reconciled criterion"]);
        assert_eq!(read.completion(mixed_comp_id)["actor"]["actor_id"], "third");
        read.assert_healthy();
    });
    assert_repeat_sync_is_noop(local, &["--require-full-apply"]);
}

#[test]
fn completed_task_mixed_completion_and_acceptance_refusals_resolve_in_one_pass() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _remote) = new_hosts(fixture.path());
    let divergent_ref = local.add_ref("Divergent unrelated task");
    let mixed_comp_ref = local.add_ref("Mixed completion target");
    let mixed_acc_ref = local.add_ref("Mixed acceptance bindings target");
    local.work(&["update", &mixed_acc_ref, "--accept", "Mixed base criterion"]);
    local.work(&["claim", &mixed_acc_ref]);
    local.work(&["done", &mixed_acc_ref, "Mixed acc completed"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [mixed_comp_id, mixed_acc_id] = sync_task_ids(
        &local,
        [
            "Mixed completion target",
            "Mixed acceptance bindings target",
        ],
    );
    let now = chrono::Utc::now();

    verify_divergent_completion_and_acceptance_bindings_resolve_together(
        fixture.path(),
        &local,
        (&mixed_comp_ref, &divergent_ref),
        (mixed_comp_id, mixed_acc_id),
        now,
    );
    verify_same_task_fast_forward_completion_and_acceptance_resolve_together(
        &local,
        mixed_comp_id,
        now,
    );

    // Peer catches up across both the divergent mixed completion+bindings
    // merge and the same-task fast-forward completion+acceptance merge in one
    // strict CLI sync without re-prompting.
    let peer_catchup = plain_sync(&peer, &["--require-full-apply", "--json"]);
    assert!(
        peer_catchup.status.success(),
        "peer catch-up across mixed and same-task markers failed: {}",
        String::from_utf8_lossy(&peer_catchup.stderr)
    );
    with_store(&peer, |read| {
        let (_, peer_mixed_bindings) = read.completed_acceptance_and_bindings(mixed_acc_id);
        assert_eq!(peer_mixed_bindings.len(), 1);
        assert_eq!(peer_mixed_bindings[0]["requirement"]["check_kind"], "test");
        let (peer_same_acc, _) = read.completed_acceptance_and_bindings(mixed_comp_id);
        assert_eq!(peer_same_acc, vec!["Same-task reconciled criterion"]);
        assert_eq!(read.completion(mixed_comp_id)["actor"]["actor_id"], "third");
        read.assert_healthy();
    });
}

fn resolve_peer_acceptance_edit_to_b(
    peer: &Host,
    completed_a_tip: &str,
    target_id: engram::WorkId,
) {
    let mut peer_b = sync_task_file(peer, target_id);
    peer_b["acceptance"] = serde_json::json!(["Resolved criteria B"]);
    commit_task_overrides_to_remote(
        peer,
        completed_a_tip,
        &[(target_id, &peer_b)],
        "Incoming B edit for peer to resolve",
    );
    let refused = plain_sync(peer, &["--require-full-apply", "--no-push", "--json"]);
    let err = String::from_utf8(refused.stderr).unwrap();
    assert!(!refused.status.success(), "{err}");
    let cid = conflict_id_from_stderr(&err);
    let resolved = plain_sync(
        peer,
        &[
            "--require-full-apply",
            "--no-push",
            "--json",
            "--resolve-conflict",
            &cid,
        ],
    );
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    run_sync(peer, &["--require-full-apply"]);
}

fn verify_pre_completion_fork_carries_settled_criteria(
    early_fork: &Host,
    early_ref: &str,
    early_id: engram::WorkId,
    target_id: engram::WorkId,
) {
    // `early_fork` (forked while `target_ref` was still Open) exports an
    // unrelated task and syncs against M1(B), publishing an ordinary clean
    // merge M_early = (open_A_fork, M1_completed_B) that carries B.
    early_fork.work(&[
        "update",
        early_ref,
        "--title",
        "Early fork unrelated update",
    ]);
    let early_sync = plain_sync(early_fork, &["--require-full-apply", "--json"]);
    assert!(
        early_sync.status.success(),
        "pre-completion fork syncing peer completion+choice must succeed: {}",
        String::from_utf8_lossy(&early_sync.stderr)
    );
    with_store(early_fork, |read| {
        assert_eq!(read.title(early_id), "Early fork unrelated update");
        assert_eq!(
            read.completed_acceptance_and_bindings(target_id).0,
            vec!["Resolved criteria B"]
        );
    });
}

fn verify_divergent_title_edit_carries_settled_criteria(
    local: &Host,
    completed_a_tip: &str,
    target_id: engram::WorkId,
    local_seal: &[u8],
) {
    // `local` (at Completed A) edits the same task's title (retaining A) and
    // strict-syncs against remote M_early(B). Both the pre-completion open
    // parent of M_early and local's title-only parent leave acceptance
    // unchanged from their merge bases, so verified B carries forward cleanly.
    local.git(&["merge", "--ff-only", completed_a_tip]);
    let task_path = local
        .data()
        .join(format!(".engram/tasks/{}.json", target_id.0));
    let updated_title_json = fs::read_to_string(&task_path).unwrap().replace(
        "Divergent carry target",
        "Local title edit on completed task",
    );
    fs::write(&task_path, updated_title_json).unwrap();
    local.commit("Local title edit on completed task");
    local.receipt("import", &[]);
    start_at_confirmed_head(local);
    let local_sync = plain_sync(local, &["--require-full-apply", "--json"]);
    assert!(
        local_sync.status.success(),
        "clean divergent title+verified-acceptance merge over pre-completion fork must succeed: {}",
        String::from_utf8_lossy(&local_sync.stderr)
    );
    with_store(local, |read| {
        assert_eq!(read.title(target_id), "Local title edit on completed task");
        assert_eq!(
            read.completed_acceptance_and_bindings(target_id).0,
            vec!["Resolved criteria B"]
        );
        read.assert_healthy();
    });
    assert_eq!(seal(local, target_id), local_seal);
}

fn verify_laggard_divergent_export_carries_settled_criteria(
    laggard: &Host,
    other_ref: &str,
    other_id: engram::WorkId,
    target_id: engram::WorkId,
) {
    // `laggard` (still at Completed A) exports an unrelated task edit and
    // strict-syncs against remote's clean merge chain, converging to B without
    // reopening a conflict.
    laggard.work(&["update", other_ref, "--title", "Laggard unrelated export Z"]);
    let laggard_sync = plain_sync(laggard, &["--require-full-apply", "--json"]);
    assert!(
        laggard_sync.status.success(),
        "laggard divergent merge against peer's merged verified choice must succeed: {}",
        String::from_utf8_lossy(&laggard_sync.stderr)
    );
    with_store(laggard, |read| {
        assert_eq!(read.title(other_id), "Laggard unrelated export Z");
        assert_eq!(read.title(target_id), "Local title edit on completed task");
        assert_eq!(
            read.completed_acceptance_and_bindings(target_id).0,
            vec!["Resolved criteria B"]
        );
        read.assert_healthy();
    });
    assert_repeat_sync_is_noop(laggard, &["--require-full-apply"]);
}

fn verify_separately_resolved_criteria_and_binding_prompt_once_and_settle(
    fixture_root: &Path,
    local: &Host,
    peer: &Host,
    remote: &Path,
    target_id: engram::WorkId,
) -> String {
    // Advance `peer` and `local` to Completed B (`base_b`), resolve criteria
    // B -> C on `local` (published to `origin`), and independently resolve
    // adding a binding on B on `peer` via a second remote (`branch2`).
    run_sync(peer, &["--require-full-apply"]);
    run_sync(local, &["--require-full-apply"]);
    let base_b = remote_tip(remote);
    let mut doc_c = sync_task_file(local, target_id);
    doc_c["acceptance"] = serde_json::json!(["Verified criteria C"]);
    commit_task_overrides_to_remote(
        local,
        &base_b,
        &[(target_id, &doc_c)],
        "Incoming C edit for verified resolution",
    );
    let refused_c = plain_sync(local, &["--require-full-apply", "--no-push", "--json"]);
    let err_c = String::from_utf8(refused_c.stderr).unwrap();
    assert!(!refused_c.status.success(), "{err_c}");
    let cid_c = conflict_id_from_stderr(&err_c);
    let resolved_c = plain_sync(
        local,
        &[
            "--require-full-apply",
            "--no-push",
            "--json",
            "--resolve-conflict",
            &cid_c,
        ],
    );
    assert!(
        resolved_c.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved_c.stderr)
    );
    run_sync(local, &["--require-full-apply"]);

    // Syncing `peer` against `origin` shows the Git-merged proposal
    // (C + binding) through `completed_acceptance_conflict`; accepting the
    // proposed combination once settles it for both sides.
    let mut doc_b_bound = sync_task_file(peer, target_id);
    doc_b_bound["acceptance_bindings"] = serde_json::json!([
        { "criterion": 1, "requirement": { "check_kind": "test" } }
    ]);
    let branch2_remote = fixture_root.join("remote-branch2.git");
    let clone_status = std::process::Command::new("git")
        .args([
            "clone",
            "--bare",
            remote.to_str().unwrap(),
            branch2_remote.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(clone_status.success());
    peer.git(&["remote", "add", "branch2", branch2_remote.to_str().unwrap()]);
    commit_task_overrides_to_remote_ref(
        peer,
        "branch2",
        true,
        &base_b,
        &[(target_id, &doc_b_bound)],
        "Incoming binding edit on B for independent resolution",
    );
    let refused_bind = plain_sync(peer, &["--remote", "branch2", "--no-push", "--json"]);
    let err_bind = String::from_utf8(refused_bind.stderr).unwrap();
    assert!(!refused_bind.status.success(), "{err_bind}");
    let cid_bind = conflict_id_from_stderr(&err_bind);
    let resolved_bind = plain_sync(
        peer,
        &[
            "--remote",
            "branch2",
            "--no-push",
            "--json",
            "--resolve-conflict",
            &cid_bind,
        ],
    );
    assert!(
        resolved_bind.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved_bind.stderr)
    );
    let combined_refused = plain_sync(peer, &["--require-full-apply", "--json"]);
    let combined_err = String::from_utf8(combined_refused.stderr).unwrap();
    assert!(
        !combined_refused.status.success()
            && combined_err.contains(&format!("task={}", target_id.0))
            && combined_err.contains("code=completed_acceptance_conflict"),
        "clean merge of separately resolved criteria and binding must prompt once:\n{combined_err}"
    );
    let combined_cid = conflict_id_from_stderr(&combined_err);
    // The isolated conflict worktree already contains the Git-merged proposal
    // (criteria C + binding 1); accepting it as-is settles the pair cleanly.
    let proposed: Value = serde_json::from_slice(
        &fs::read(
            peer.checkout()
                .join(".engram-conflicts")
                .join(&combined_cid)
                .join(".engram/tasks")
                .join(format!("{}.json", target_id.0)),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        proposed["acceptance"],
        serde_json::json!(["Verified criteria C"])
    );
    assert_eq!(
        proposed["acceptance_bindings"],
        doc_b_bound["acceptance_bindings"]
    );
    let combined_resolved = plain_sync(
        peer,
        &[
            "--require-full-apply",
            "--json",
            "--resolve-conflict",
            &combined_cid,
        ],
    );
    assert!(
        combined_resolved.status.success(),
        "accepting Git-merged criteria+binding proposal must succeed: {}",
        String::from_utf8_lossy(&combined_resolved.stderr)
    );
    // Criteria-side host (`local`) receives the settled pair via real CLI
    // without another prompt, and repeat sync is a no-op on both hosts.
    let local_received = plain_sync(local, &["--require-full-apply", "--json"]);
    assert!(
        local_received.status.success(),
        "criteria-side host receiving settled pair failed: {}",
        String::from_utf8_lossy(&local_received.stderr)
    );
    for host in [local, peer] {
        with_store(host, |read| {
            let (final_acc, final_bind) = read.completed_acceptance_and_bindings(target_id);
            assert_eq!(final_acc, vec!["Verified criteria C"]);
            assert_eq!(final_bind.len(), 1);
            read.assert_healthy();
        });
        assert_repeat_sync_is_noop(host, &["--require-full-apply"]);
    }
    base_b
}

fn verify_superseded_choice_after_merge_revert_refused_under_combined_diff(
    local: &Host,
    laggard: &Host,
    remote: &Path,
    base_b: &str,
    target_id: engram::WorkId,
) {
    // Superseded-choice check under `log.diffMerges=combined`: an earlier
    // resolution marker matches the final (C + binding) tuple, and a later
    // two-parent merge reverts it back to `base_b` (matching its second parent
    // so `log.diffMerges=combined` would hide the diff) before an unmarked
    // commit re-applies (C + binding). `laggard` (at `base_b`, with
    // `log.diffMerges=combined`) must traverse `--diff-merges=separate` and
    // reject the superseded choice.
    let settled_tip = remote_tip(remote);
    let settled_doc = sync_task_file(local, target_id);
    let base_b_tree = String::from_utf8(data_worktree::git(
        local.checkout(),
        &["rev-parse", &format!("{base_b}^{{tree}}")],
    ))
    .unwrap()
    .trim()
    .to_owned();
    let merge_revert_tip = String::from_utf8(data_worktree::git(
        local.checkout(),
        &identity(&[
            "commit-tree",
            &base_b_tree,
            "-p",
            &settled_tip,
            "-p",
            base_b,
            "-m",
            "Unmarked merge revert back to base_b after settled C+binding",
        ]),
    ))
    .unwrap()
    .trim()
    .to_owned();
    local.git(&[
        "push",
        "origin",
        &format!("{merge_revert_tip}:refs/heads/engram-data"),
    ]);
    commit_task_overrides_to_remote(
        local,
        &merge_revert_tip,
        &[(target_id, &settled_doc)],
        "Unmarked re-apply of C+binding after merge revert",
    );
    laggard.git(&["config", "log.diffMerges", "combined"]);
    let sup_sync = plain_sync(laggard, &["--require-full-apply", "--json"]);
    let sup_err = String::from_utf8(sup_sync.stderr).unwrap();
    assert!(
        !sup_sync.status.success(),
        "superseded resolution followed by unmarked revert+reapply must be refused even under log.diffMerges=combined"
    );
    assert!(
        sup_err.contains(&format!("task={}", target_id.0))
            && sup_err.contains("code=completed_acceptance_conflict"),
        "expected completed_acceptance_conflict for superseded choice:\n{sup_err}"
    );
}

#[test]
fn completed_task_acceptance_divergent_carry_forward() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let laggard = Host::new(fixture.path(), "laggard");
    let early_fork = Host::new(fixture.path(), "early_fork");
    for host in [&laggard, &early_fork] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }

    let target_ref = local.add_ref("Divergent carry target");
    let other_ref = local.add_ref("Unrelated receiver export task");
    let early_ref = local.add_ref("Pre-completion fork unrelated task");
    local.work(&["update", &target_ref, "--accept", "Base criteria A"]);
    // Seed all hosts while `target_ref` is still Open at A so `early_fork`'s
    // later unrelated export forks before completion.
    publish_seed(&local, &peer, false);
    for host in [&early_fork, &laggard] {
        host.merge_from(&local);
        host.receipt("import", &["--empty-basis"]);
    }
    for host in [&local, &peer, &laggard, &early_fork] {
        start_at_confirmed_head(host);
    }

    // Complete `target_ref` at A and advance `local`, `peer`, and `laggard` to
    // that completed state while `early_fork` stays at the pre-completion fork.
    local.work(&["claim", &target_ref]);
    local.work(&["done", &target_ref, "Completed at A"]);
    for host in [&local, &peer, &laggard] {
        run_sync(host, &["--require-full-apply"]);
    }
    let completed_a_tip = remote_tip(&remote);
    let [target_id, other_id, early_id] = sync_task_ids(
        &local,
        [
            "Divergent carry target",
            "Unrelated receiver export task",
            "Pre-completion fork unrelated task",
        ],
    );
    let local_seal = seal(&local, target_id);

    resolve_peer_acceptance_edit_to_b(&peer, &completed_a_tip, target_id);
    verify_pre_completion_fork_carries_settled_criteria(
        &early_fork,
        &early_ref,
        early_id,
        target_id,
    );
    verify_divergent_title_edit_carries_settled_criteria(
        &local,
        &completed_a_tip,
        target_id,
        &local_seal,
    );
    verify_laggard_divergent_export_carries_settled_criteria(
        &laggard, &other_ref, other_id, target_id,
    );
    let base_b = verify_separately_resolved_criteria_and_binding_prompt_once_and_settle(
        fixture.path(),
        &local,
        &peer,
        &remote,
        target_id,
    );
    verify_superseded_choice_after_merge_revert_refused_under_combined_diff(
        &local, &laggard, &remote, &base_b, target_id,
    );
}

#[test]
fn peer_reopen_with_acceptance_edit_under_text_conflict_not_blocked_by_acceptance_message() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _remote) = new_hosts(fixture.path());
    let task_ref = local.add_ref("Peer reopen text conflict target");
    local.work(&["update", &task_ref, "--accept", "Base criteria A"]);
    local.work(&["claim", &task_ref]);
    local.work(&["done", &task_ref, "Completed at A"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let task_id = sync_task_id(&local, "Peer reopen text conflict target");
    let local_seal = seal(&local, task_id);

    // Peer reopens the completed task, updates acceptance criteria to B, and
    // changes the title, then publishes to remote.
    peer.service()
        .work_update_on(
            Some(&task_ref),
            engram::WorkUpdateInput::Reopen {
                reason: "Reopen to revise criteria".into(),
                idempotency_key: "peer-reopen".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    peer.work(&[
        "update",
        &task_ref,
        "--title",
        "Peer reopened title",
        "--accept",
        "Peer revised criteria B",
    ]);
    run_sync(&peer, &["--require-full-apply"]);

    // Local (still Completed at A) edits the title on the same task -> Git
    // text conflict on sync.
    let task_path = local
        .data()
        .join(format!(".engram/tasks/{}.json", task_id.0));
    let local_title_json = fs::read_to_string(&task_path).unwrap().replace(
        "Peer reopen text conflict target",
        "Local title on completed task",
    );
    fs::write(&task_path, local_title_json).unwrap();
    local.commit("Local title on completed task");
    local.receipt("import", &[]);
    start_at_confirmed_head(&local);

    let opened = plain_sync(&local, &["--no-push", "--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);

    // Choosing the peer's reopened Open(B) document (with local's title) must
    // NOT be rejected by completion::message() with "cannot reopen the task";
    // it passes through to normal writer admission, which refuses the
    // unsupported Completed -> Open lifecycle transition while keeping the
    // saved conflict open for retry.
    let mut reopened_doc = sync_task_file(&peer, task_id);
    reopened_doc["title"] = serde_json::json!("Local title on completed task");
    write_conflict_task(&local, &cid, task_id, &reopened_doc);
    let reopen_attempt = plain_sync(&local, &["--no-push", "--json", "--resolve-conflict", &cid]);
    let reopen_err = String::from_utf8(reopen_attempt.stderr).unwrap();
    assert!(
        !reopen_attempt.status.success(),
        "normal folder admission must still reject Completed -> Open lifecycle transition"
    );
    assert!(
        !reopen_err.contains("cannot reopen the task")
            && !reopen_err.contains("invalid completion choice"),
        "message() must leave peer reopen to normal admission, not refuse as invalid choice:\n{reopen_err}"
    );
    assert!(
        reopen_err.contains("unsupported_fields") && reopen_err.contains("lifecycle"),
        "expected normal admission unsupported_fields refusal on lifecycle after message() passed:\n{reopen_err}"
    );

    // Resolving the same saved conflict to local's Completed state with peer's
    // revised acceptance B succeeds unconditionally with the acceptance marker.
    let mut kept_completed = sync_task_file(&local, task_id);
    kept_completed["acceptance"] = serde_json::json!(["Peer revised criteria B"]);
    write_conflict_task(&local, &cid, task_id, &kept_completed);
    let resolved = plain_sync(&local, &["--no-push", "--json", "--resolve-conflict", &cid]);
    assert!(
        resolved.status.success(),
        "keeping local completion with peer acceptance B must succeed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    with_store(&local, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(task_id).0,
            vec!["Peer revised criteria B"]
        );
        read.assert_healthy();
    });
    assert_eq!(seal(&local, task_id), local_seal);
}

fn verify_text_conflict_beside_clean_merged_acceptance_choices(
    snapshot: &test_support::DirSnapshot,
    x_id: engram::WorkId,
    y_id: engram::WorkId,
    z_id: engram::WorkId,
) {
    for (index, (label, chosen_y)) in [
        ("peer_Y", "Peer Y criteria B"),
        ("reconciled_Y", "Reconciled Y criteria C"),
        ("local_Y", "Base Y criteria A"),
    ]
    .into_iter()
    .enumerate()
    {
        let run_dir = test_support::temp_home().unwrap();
        let (local, peer, remote) = restore_hosts(run_dir.path(), snapshot);
        let peer_at_b = Host::at(run_dir.path(), "peer_at_b");
        data_worktree::relink(peer_at_b.checkout());
        peer_at_b.git(&["remote", "set-url", "origin", remote.to_str().unwrap()]);
        let local_seal = seal(&local, y_id);

        // Open the Git text conflict on X; on the first iteration also verify
        // full comparison-dir output, default metadata-only redisplay, and
        // fresh comparison-dir redisplay (the pre-resolution snapshot is
        // identical across all three choices).
        let cid = if index == 0 {
            let cmp_dir = run_dir.path().join("cmp");
            let opened = plain_sync(
                &local,
                &["--json", "--comparison-dir", cmp_dir.to_str().unwrap()],
            );
            let open_err = String::from_utf8(opened.stderr).unwrap();
            assert!(!opened.status.success(), "{label}: {open_err}");
            let cid = conflict_id_from_stderr(&open_err);
            assert!(
                open_err.contains(&format!("edit=.engram/tasks/{}.json", x_id.0))
                    && open_err.contains(&format!("task={}", y_id.0))
                    && open_err.contains("code=completed_acceptance_conflict")
                    && open_err.contains("field=acceptance"),
                "{label}: expected both text conflict X and typed acceptance refusal Y in stderr:\n{open_err}"
            );
            let default_redisplay = plain_sync(&local, &["--json"]);
            let default_err = String::from_utf8(default_redisplay.stderr).unwrap();
            assert!(
                !default_redisplay.status.success()
                    && default_err.contains(&format!("edit=.engram/tasks/{}.json", x_id.0))
                    && default_err.contains("git_task_conflicts=[")
                    && default_err.contains(&format!("\"task\":\"{}\"", x_id.0))
                    && default_err.contains(&format!("\"task\":\"{}\"", y_id.0))
                    && default_err.contains(&format!("task={}", y_id.0))
                    && default_err.contains("code=completed_acceptance_conflict"),
                "{label}: default stderr must preserve X and Y git_task_conflicts alongside typed refusal:\n{default_err}"
            );
            let rows: Vec<Value> =
                serde_json::from_slice(&fs::read(cmp_dir.join("git_task_conflicts.json")).unwrap())
                    .unwrap();
            assert!(
                rows.iter().any(|r| r["task"] == x_id.0.to_string()),
                "{label}: comparison must include Git-conflicted X: {rows:?}"
            );
            let y_row = rows
                .iter()
                .find(|r| r["task"] == y_id.0.to_string())
                .expect("comparison must include clean-merged acceptance refusal Y");
            assert_eq!(y_row["reason"], "completed_acceptance_conflict");
            assert_eq!(y_row["field"], "acceptance");

            let cmp_dir2 = run_dir.path().join("cmp2");
            let redisplay = plain_sync(
                &local,
                &["--json", "--comparison-dir", cmp_dir2.to_str().unwrap()],
            );
            assert!(!redisplay.status.success());
            let rows2: Vec<Value> = serde_json::from_slice(
                &fs::read(cmp_dir2.join("git_task_conflicts.json")).unwrap(),
            )
            .unwrap();
            assert!(
                rows2.iter().any(|r| r["task"] == x_id.0.to_string())
                    && rows2.iter().any(|r| {
                        r["task"] == y_id.0.to_string()
                            && r["reason"] == "completed_acceptance_conflict"
                            && r["field"] == "acceptance"
                    }),
                "{label}: redisplay must preserve X and typed Y row: {rows2:?}"
            );
            cid
        } else {
            let opened = plain_sync(&local, &["--json"]);
            let open_err = String::from_utf8(opened.stderr).unwrap();
            assert!(!opened.status.success(), "{label}: {open_err}");
            conflict_id_from_stderr(&open_err)
        };

        // Resolve X's text conflict and set Y to the chosen acceptance.
        fs::write(
            local
                .checkout()
                .join(".engram-conflicts")
                .join(&cid)
                .join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
        let mut resolved_x = sync_task_file(&local, x_id);
        resolved_x["title"] = serde_json::json!("Resolved X title");
        write_conflict_task(&local, &cid, x_id, &resolved_x);
        let mut resolved_y = sync_task_file(&local, y_id);
        resolved_y["acceptance"] = serde_json::json!([chosen_y]);
        write_conflict_task(&local, &cid, y_id, &resolved_y);

        // On the local_Y run, first verify that tampering with unrelated
        // completed task Z's acceptance in the conflict editor is refused
        // before publishing specifically because Z lacks a verified acceptance
        // choice.
        if label == "local_Y" {
            let orig_z = sync_task_file(&local, z_id);
            let mut bad_z = orig_z.clone();
            bad_z["acceptance"] = serde_json::json!(["Tampered Z criteria"]);
            write_conflict_task(&local, &cid, z_id, &bad_z);
            let bad = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
            let bad_err = String::from_utf8(bad.stderr).unwrap();
            assert!(
                !bad.status.success(),
                "tampering with unrelated completed task Z must be refused"
            );
            assert!(
                bad_err.contains(&z_id.0.to_string())
                    && bad_err.contains("stage=resolution_import_admission")
                    && bad_err.contains("code=completed_acceptance_conflict")
                    && bad_err.contains("field=acceptance"),
                "expected writer admission refusal naming Z and completed_acceptance_conflict on acceptance:\n{bad_err}"
            );
            write_conflict_task(&local, &cid, z_id, &orig_z);
        }

        let resolved = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
        assert!(
            resolved.status.success(),
            "{label}: resolve must succeed: {}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        with_store(&local, |read| {
            assert_eq!(read.title(x_id), "Resolved X title");
            assert_eq!(
                read.completed_acceptance_and_bindings(y_id).0,
                vec![chosen_y]
            );
            read.assert_healthy();
        });
        assert_eq!(seal(&local, y_id), local_seal);

        // Verify the published merge commit carries Engram-Acceptance-Choices-v1
        // for Y, and that a peer (enrolled at base OR at incoming_parent B)
        // imports the result cleanly.
        let tip = remote_tip(&remote);
        let msg = String::from_utf8(data_worktree::git(
            local.checkout(),
            &["show", "-s", "--format=%B", &tip],
        ))
        .unwrap();
        assert!(
            msg.contains("Engram-Acceptance-Choices-v1:") && msg.contains(&y_id.0.to_string()),
            "{label}: expected acceptance marker for Y in commit message:\n{msg}"
        );
        for receiver in [&peer, &peer_at_b] {
            run_sync(receiver, &["--require-full-apply"]);
            with_store(receiver, |read| {
                assert_eq!(read.title(x_id), "Resolved X title");
                assert_eq!(
                    read.completed_acceptance_and_bindings(y_id).0,
                    vec![chosen_y]
                );
                read.assert_healthy();
            });
            assert_repeat_sync_is_noop(receiver, &["--require-full-apply"]);
        }
    }
}

fn verify_text_conflict_beside_clean_merged_dual_completion_and_acceptance(
    snapshot: &test_support::DirSnapshot,
    base_tip: &str,
    x_id: engram::WorkId,
    y_id: engram::WorkId,
) {
    // Git text conflict on X alongside a clean-merged incoming replacement of
    // BOTH completion identity AND acceptance on completed Y: Y must be
    // classified at opening (`completed_task_conflict` / `completion,acceptance`),
    // receive conflict markers, and resolve cleanly with BOTH completion and
    // acceptance markers when choosing incoming or reconciled Y.
    let run_dir = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(run_dir.path(), snapshot);
    // Reset the restored temp bare remote back to `base_tip` so this
    // independent scenario pushes cleanly from `base_tip`.
    data_worktree::git(&remote, &["update-ref", "refs/heads/engram-data", base_tip]);
    let mut peer_x = sync_task_file(&peer, x_id);
    peer_x["title"] = serde_json::json!("Peer dual-text X title");
    let mut peer_y = sync_task_file(&peer, y_id);
    peer_y["completion"]["actor"]["actor_id"] = serde_json::json!("peer/recomplete-y");
    peer_y["acceptance"] = serde_json::json!(["Peer Y criteria B2"]);
    commit_task_overrides_to_remote(
        &peer,
        base_tip,
        &[(x_id, &peer_x), (y_id, &peer_y)],
        "Peer edits X title and replaces completed Y identity+acceptance",
    );

    let opened = plain_sync(&local, &["--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    assert!(
        open_err.contains(&format!("edit=.engram/tasks/{}.json", x_id.0))
            && open_err.contains(&format!("task={}", y_id.0))
            && open_err.contains("code=unsupported_fields,completed_acceptance_conflict")
            && open_err.contains("field=completion,acceptance"),
        "expected text conflict X plus dual completion+acceptance classification for Y:\n{open_err}"
    );
    // Y's materialized conflict file must carry completion conflict markers.
    let y_conflict_text = fs::read_to_string(local.checkout().join(format!(
        ".engram-conflicts/{cid}/.engram/tasks/{}.json",
        y_id.0
    )))
    .unwrap();
    assert!(
        y_conflict_text.contains("<<<<<<< local") && y_conflict_text.contains(">>>>>>> incoming"),
        "expected completion conflict markers in Y:\n{y_conflict_text}"
    );

    let mut resolved_x = sync_task_file(&local, x_id);
    resolved_x["title"] = serde_json::json!("Resolved dual-text X title");
    write_conflict_task(&local, &cid, x_id, &resolved_x);
    let mut reconciled_y = peer_y.clone();
    reconciled_y["acceptance"] = serde_json::json!(["Reconciled dual-text Y criteria C2"]);
    write_conflict_task(&local, &cid, y_id, &reconciled_y);

    let resolved = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
    assert!(
        resolved.status.success(),
        "resolving X + incoming completion + reconciled acceptance on Y must succeed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let tip = remote_tip(&remote);
    let msg = String::from_utf8(data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%B", &tip],
    ))
    .unwrap();
    assert!(
        msg.contains("Engram-Completion-Refusal-v1:")
            && msg.contains("Engram-Acceptance-Choices-v1:")
            && msg.contains(&y_id.0.to_string()),
        "expected both Engram-Completion-Refusal-v1 and Engram-Acceptance-Choices-v1 for Y:\n{msg}"
    );
    run_sync(&peer, &["--require-full-apply"]);
    for host in [&local, &peer] {
        with_store(host, |read| {
            assert_eq!(read.title(x_id), "Resolved dual-text X title");
            assert_eq!(
                read.completed_acceptance_and_bindings(y_id).0,
                vec!["Reconciled dual-text Y criteria C2"]
            );
            read.assert_healthy();
        });
    }
}

#[test]
fn git_text_conflict_alongside_clean_merged_completed_acceptance_conflict() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let text_ref = local.add_ref("Text conflict task X");
    let acc_ref = local.add_ref("Clean merged acceptance task Y");
    let unrelated_ref = local.add_ref("Unrelated completed task Z");
    local.work(&["update", &acc_ref, "--accept", "Base Y criteria A"]);
    local.work(&["update", &unrelated_ref, "--accept", "Base Z criteria"]);
    for r in [&acc_ref, &unrelated_ref] {
        local.work(&["claim", r]);
        local.work(&["done", r, "Completed baseline"]);
    }
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [x_id, y_id, z_id] = sync_task_ids(
        &local,
        [
            "Text conflict task X",
            "Clean merged acceptance task Y",
            "Unrelated completed task Z",
        ],
    );
    let base_tip = sync_head(&peer);

    // Peer modifies X's title (causing a Git text conflict with local) AND
    // edits completed task Y's acceptance A -> B (cleanly merged by Git).
    let mut peer_x = sync_task_file(&peer, x_id);
    peer_x["title"] = serde_json::json!("Peer title on X");
    let mut peer_y = sync_task_file(&peer, y_id);
    peer_y["acceptance"] = serde_json::json!(["Peer Y criteria B"]);
    let peer_at_b = Host::new(fixture.path(), "peer_at_b");
    peer_at_b.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    let incoming_tip = commit_task_overrides_to_remote(
        &peer,
        &base_tip,
        &[(x_id, &peer_x), (y_id, &peer_y)],
        "Peer edits X title and completed Y acceptance",
    );
    // Enroll `peer_at_b` directly at `incoming_tip` (where Y is Completed B)
    // so it exercises the reverse B -> A transition when local chooses local_Y.
    peer_at_b.git(&["fetch", "origin", "engram-data"]);
    peer_at_b.git(&["checkout", "-B", "engram-data", &incoming_tip]);
    peer_at_b.receipt("import", &["--empty-basis"]);
    start_at_confirmed_head(&peer_at_b);

    // Local edits X's title so X has a genuine Git text conflict while Y
    // merges cleanly with peer's acceptance B.
    local.work(&["update", &text_ref, "--title", "Local title on X"]);
    let snapshot = test_support::DirSnapshot::capture(fixture.path());

    verify_text_conflict_beside_clean_merged_acceptance_choices(&snapshot, x_id, y_id, z_id);
    verify_text_conflict_beside_clean_merged_dual_completion_and_acceptance(
        &snapshot, &base_tip, x_id, y_id,
    );
}

#[test]
fn coexisting_local_and_peer_facing_acceptance_refusals_settle_in_one_resolve() {
    // Coexisting local incoming acceptance refusal on X and peer-facing
    // acceptance refusal on Y (local enrolled at a descendant with unmarked Y
    // acceptance edit; peer edited X acceptance without a marker; clean Git
    // merge keeps both): opening must record and display BOTH X and Y so a
    // single `--resolve-conflict` settles both and syncs cleanly to the peer.
    let fixture = test_support::temp_home().unwrap();
    let (seed, peer, remote) = new_hosts(fixture.path());
    let x_ref = seed.add_ref("Coexist X");
    let y_ref = seed.add_ref("Coexist Y");
    seed.work(&["update", &x_ref, "--accept", "X criteria A"]);
    seed.work(&["update", &y_ref, "--accept", "Y criteria A"]);
    for r in [&x_ref, &y_ref] {
        seed.work(&["claim", r]);
        seed.work(&["done", r, "Completed baseline"]);
    }
    publish_seed(&seed, &peer, false);
    for host in [&seed, &peer] {
        start_at_confirmed_head(host);
    }
    let [x_id, y_id] = sync_task_ids(&seed, ["Coexist X", "Coexist Y"]);
    let base_tip = sync_head(&peer);

    // Push a descendant with an unmarked acceptance edit on Y, enroll `local`
    // at that descendant (so local holds Y=B without a marker), then reset the
    // bare test remote to `base_tip` and push a divergent branch from
    // `base_tip` with an unmarked acceptance edit on X (keeping Y=A).
    let mut y_local_doc = sync_task_file(&seed, y_id);
    y_local_doc["acceptance"] = serde_json::json!(["Y criteria B local"]);
    let local_tip = commit_task_overrides_to_remote(
        &seed,
        &base_tip,
        &[(y_id, &y_local_doc)],
        "Unmarked local Y acceptance edit",
    );
    let local = Host::new(fixture.path(), "local_coexist");
    local.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    local.git(&["fetch", "origin", "engram-data"]);
    local.git(&["checkout", "-B", "engram-data", &local_tip]);
    local.receipt("import", &["--empty-basis"]);
    start_at_confirmed_head(&local);
    with_store(&local, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Y criteria B local"]
        );
    });

    data_worktree::git(
        &remote,
        &["update-ref", "refs/heads/engram-data", &base_tip],
    );
    let mut x_peer_doc = sync_task_file(&peer, x_id);
    x_peer_doc["acceptance"] = serde_json::json!(["X criteria B peer"]);
    let peer_tip = commit_task_overrides_to_remote(
        &peer,
        &base_tip,
        &[(x_id, &x_peer_doc)],
        "Unmarked peer X acceptance edit",
    );
    assert_ne!(local_tip, peer_tip);

    // Local syncs against `peer_tip`: clean Git merge keeps X=B_peer and
    // Y=B_local. Opening must report BOTH X (local refusal) and Y
    // (peer-facing refusal) so one resolve settles both.
    let opened = plain_sync(&local, &["--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    assert!(
        open_err.contains(&x_id.0.to_string())
            && open_err.contains(&y_id.0.to_string())
            && open_err.contains("completed_acceptance_conflict"),
        "expected opening refusal to name both local-refused X and peer-facing Y:\n{open_err}"
    );

    // Keep the merged X=B_peer and Y=B_local in the editor and resolve once.
    let resolved = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
    assert!(
        resolved.status.success(),
        "single resolve must settle both local X and peer-facing Y: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    with_store(&local, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(x_id).0,
            vec!["X criteria B peer"]
        );
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Y criteria B local"]
        );
    });
    let tip = remote_tip(&remote);
    let msg = String::from_utf8(data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%B", &tip],
    ))
    .unwrap();
    assert!(
        msg.contains("Engram-Acceptance-Choices-v1:")
            && msg.contains(&x_id.0.to_string())
            && msg.contains(&y_id.0.to_string()),
        "expected Engram-Acceptance-Choices-v1 covering both X and Y:\n{msg}"
    );

    // Peer catches up from base_tip without another prompt and receives both.
    run_sync(&peer, &["--require-full-apply"]);
    with_store(&peer, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(x_id).0,
            vec!["X criteria B peer"]
        );
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Y criteria B local"]
        );
    });
    assert_repeat_sync_is_noop(&local, &[]);
    assert_repeat_sync_is_noop(&peer, &["--require-full-apply"]);
    for host in [&local, &peer] {
        with_store(host, StoreRead::assert_healthy);
    }
}

#[test]
fn sanctioned_local_reopen_and_recomplete_beside_text_conflict_succeeds() {
    // Sanctioned local reopen + acceptance edit + recompletion (new completion
    // identity) beside an unrelated Git text conflict must NOT be blocked by
    // completed-acceptance conflict detection or peer_refusal.
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let text_ref = local.add_ref("Unrelated text conflict X");
    let recompleted_ref = local.add_ref("Reopened and recompleted task");
    local.work(&["update", &recompleted_ref, "--accept", "Old criteria A"]);
    local.work(&["claim", &recompleted_ref]);
    local.work(&["done", &recompleted_ref, "Initial completion"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [x_id, r_id] = sync_task_ids(
        &local,
        ["Unrelated text conflict X", "Reopened and recompleted task"],
    );

    // Peer edits X's title and publishes.
    peer.work(&["update", &text_ref, "--title", "Peer title X"]);
    run_sync(&peer, &["--require-full-apply"]);

    // Local edits X's title (causing a Git text conflict) AND follows the
    // sanctioned route on `recompleted_ref`: reopen -> update acceptance ->
    // claim -> done (giving a distinct completion identity).
    local.work(&["update", &text_ref, "--title", "Local title X"]);
    local
        .service()
        .work_update_on(
            Some(&recompleted_ref),
            engram::WorkUpdateInput::Reopen {
                reason: "Revise criteria".into(),
                idempotency_key: "reopen-revise".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    local.work(&["update", &recompleted_ref, "--accept", "Revised criteria B"]);
    local.work(&["claim", &recompleted_ref]);
    local.work(&["done", &recompleted_ref, "Recompleted at B"]);

    let opened = plain_sync(&local, &["--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    assert!(
        !open_err.contains(&format!("task={}", r_id.0)),
        "re-completed task with distinct completion identity must not be misclassified as acceptance-only conflict:\n{open_err}"
    );

    fs::write(
        local
            .checkout()
            .join(".engram-conflicts")
            .join(&cid)
            .join(".engram/project.json"),
        sync_file(&local, ".engram/project.json"),
    )
    .unwrap();
    let mut resolved_x = sync_task_file(&local, x_id);
    resolved_x["title"] = serde_json::json!("Resolved X beside recompletion");
    write_conflict_task(&local, &cid, x_id, &resolved_x);
    let resolved = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
    assert!(
        resolved.status.success(),
        "resolving X beside sanctioned local reopen+recomplete must succeed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    assert_eq!(remote_tip(&remote), sync_head(&local));
    with_store(&local, |read| {
        assert_eq!(read.title(x_id), "Resolved X beside recompletion");
        assert_eq!(
            read.completed_acceptance_and_bindings(r_id).0,
            vec!["Revised criteria B"]
        );
        read.assert_healthy();
    });
}

#[test]
fn mixed_held_editor_preserves_and_resolves_clean_merged_completed_acceptance() {
    // Mixed held editor (released SQLite held task H + Git text conflict X +
    // clean-merged completed acceptance change on Y): Y must be detected
    // against real Git parents, exposed in the comparison, and authorized via
    // Engram-Acceptance-Choices-v1 on resolve.
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let held_ref = local.add_ref("Held claimed task H");
    let text_ref = local.add_ref("Text conflict task X");
    let acc_ref = local.add_ref("Completed acceptance task Y");
    local.work(&["update", &acc_ref, "--accept", "Base Y criteria A"]);
    local.work(&["claim", &acc_ref]);
    local.work(&["done", &acc_ref, "Completed Y at A"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [h_id, x_id, y_id] = sync_task_ids(
        &local,
        [
            "Held claimed task H",
            "Text conflict task X",
            "Completed acceptance task Y",
        ],
    );
    let local_seal = seal(&local, y_id);
    let base_tip = sync_head(&peer);

    // Peer edits H's title, X's title, AND completed task Y's acceptance.
    let mut peer_h = sync_task_file(&peer, h_id);
    peer_h["title"] = serde_json::json!("Peer title H");
    let mut peer_x = sync_task_file(&peer, x_id);
    peer_x["title"] = serde_json::json!("Peer title X");
    let mut peer_y = sync_task_file(&peer, y_id);
    peer_y["acceptance"] = serde_json::json!(["Peer Y criteria B"]);
    commit_task_overrides_to_remote(
        &peer,
        &base_tip,
        &[(h_id, &peer_h), (x_id, &peer_x), (y_id, &peer_y)],
        "Peer edits H, X, and completed Y acceptance",
    );

    // Local edits X (unclaimed -> exported into local sync commit, causing a
    // real Git text conflict on X) and claims + edits H (held local planning
    // -> causes mixed held editor with `opening.held = Some`).
    local.work(&["update", &text_ref, "--title", "Local title X"]);
    local.work(&["claim", &held_ref]);
    local.work(&["update", &held_ref, "--title", "Local held title H"]);

    let cmp_dir = fixture.path().join("mixed-held-cmp");
    let opened = plain_sync(
        &local,
        &["--json", "--comparison-dir", cmp_dir.to_str().unwrap()],
    );
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    // Default output without --comparison-dir must preserve metadata-only
    // git_task_conflicts rows for held H, text-conflicted X, and Y.
    let held_default = plain_sync(&local, &["--json"]);
    let held_default_err = String::from_utf8(held_default.stderr).unwrap();
    assert!(
        !held_default.status.success()
            && held_default_err.contains("git_task_conflicts=[")
            && held_default_err.contains(&format!("\"task\":\"{}\"", h_id.0))
            && held_default_err.contains(&format!("\"task\":\"{}\"", x_id.0))
            && held_default_err.contains(&format!("\"task\":\"{}\"", y_id.0))
            && held_default_err.contains(&format!("task={}", y_id.0))
            && held_default_err.contains("code=completed_acceptance_conflict"),
        "mixed held default stderr must preserve H, X, and Y rows:\n{held_default_err}"
    );
    let rows: Vec<Value> =
        serde_json::from_slice(&fs::read(cmp_dir.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    assert!(
        rows.iter().any(|r| {
            r["task"] == y_id.0.to_string()
                && r["reason"] == "completed_acceptance_conflict"
                && r["field"] == "acceptance"
        }),
        "mixed held editor comparison must expose clean-merged acceptance refusal Y: {rows:?}"
    );

    // Resolve project.json, H, X, and Y (choosing reconciled criteria C on Y).
    fs::write(
        local
            .checkout()
            .join(".engram-conflicts")
            .join(&cid)
            .join(".engram/project.json"),
        sync_file(&local, ".engram/project.json"),
    )
    .unwrap();
    let mut resolved_h = sync_task_file(&local, h_id);
    resolved_h["title"] = serde_json::json!("Resolved held title H");
    write_conflict_task(&local, &cid, h_id, &resolved_h);
    let mut resolved_x = sync_task_file(&local, x_id);
    resolved_x["title"] = serde_json::json!("Resolved text title X");
    write_conflict_task(&local, &cid, x_id, &resolved_x);
    let mut resolved_y = sync_task_file(&local, y_id);
    resolved_y["acceptance"] = serde_json::json!(["Reconciled mixed-held Y criteria C"]);
    write_conflict_task(&local, &cid, y_id, &resolved_y);

    let resolved = plain_sync(&local, &["--json", "--resolve-conflict", &cid]);
    assert!(
        resolved.status.success(),
        "mixed held editor resolve with Y acceptance choice must succeed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    with_store(&local, |read| {
        assert_eq!(read.title(h_id), "Resolved held title H");
        assert_eq!(read.title(x_id), "Resolved text title X");
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Reconciled mixed-held Y criteria C"]
        );
        read.assert_healthy();
    });
    assert_eq!(seal(&local, y_id), local_seal);
    let tip = remote_tip(&remote);
    let msg = String::from_utf8(data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%B", &tip],
    ))
    .unwrap();
    assert!(
        msg.contains("Engram-Acceptance-Choices-v1:") && msg.contains(&y_id.0.to_string()),
        "expected Engram-Acceptance-Choices-v1 for Y on mixed held resolve:\n{msg}"
    );
    run_sync(&peer, &["--require-full-apply"]);
    with_store(&peer, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Reconciled mixed-held Y criteria C"]
        );
        read.assert_healthy();
    });
}

#[test]
fn dual_completed_tasks_keep_full_completion_and_acceptance_markers_on_fast_forward() {
    // Two completed tasks whose clean incoming changes each replace BOTH
    // completion identity and acceptance criteria: both must keep their full
    // completion + acceptance classification and emit both markers on resolve.
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let first_ref = local.add_ref("Dual task A");
    let second_ref = local.add_ref("Dual task B");
    local.work(&["update", &first_ref, "--accept", "Dual A criteria 1"]);
    local.work(&["update", &second_ref, "--accept", "Dual B criteria 1"]);
    for r in [&first_ref, &second_ref] {
        local.work(&["claim", r]);
        local.work(&["done", r, "Initial completion"]);
    }
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [a_id, b_id] = sync_task_ids(&local, ["Dual task A", "Dual task B"]);
    let base_tip = sync_head(&peer);

    let bump_doc = |id| {
        let mut doc = sync_task_file(&peer, id);
        doc["completion"]["actor"]["actor_id"] = serde_json::json!("peer/recomplete");
        doc["acceptance"] = serde_json::json!([format!("Peer criteria for {}", id.0)]);
        doc
    };
    let peer_a = bump_doc(a_id);
    let peer_b = bump_doc(b_id);
    commit_task_overrides_to_remote(
        &peer,
        &base_tip,
        &[(a_id, &peer_a), (b_id, &peer_b)],
        "Incoming completion+acceptance changes on two tasks",
    );

    let opened = plain_sync(&local, &["--require-full-apply", "--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    assert!(
        open_err.contains(&a_id.0.to_string())
            && open_err.contains(&b_id.0.to_string())
            && open_err.contains("Edit the reported tasks under ")
            && open_err.contains("Correct the isolated tasks and resume"),
        "expected both dual-refusal tasks and plural instructions in stderr:\n{open_err}"
    );

    let redisplay = plain_sync(&local, &["--require-full-apply", "--json"]);
    let redisplay_err = String::from_utf8(redisplay.stderr).unwrap();
    assert!(
        !redisplay.status.success()
            && redisplay_err.contains(&a_id.0.to_string())
            && redisplay_err.contains(&b_id.0.to_string())
            && redisplay_err.contains("unsupported_fields,completed_acceptance_conflict")
            && redisplay_err.contains("completion,acceptance"),
        "fast-forward redisplay must preserve both competing completions and acceptance:\n{redisplay_err}"
    );

    // Keep incoming completion+acceptance for A, keep local completion with
    // reconciled acceptance for B.
    write_conflict_task(&local, &cid, a_id, &peer_a);
    let mut reconciled_b = sync_task_file(&local, b_id);
    reconciled_b["acceptance"] = serde_json::json!(["Reconciled B criteria"]);
    write_conflict_task(&local, &cid, b_id, &reconciled_b);

    let resolved = plain_sync(
        &local,
        &["--require-full-apply", "--json", "--resolve-conflict", &cid],
    );
    assert!(
        resolved.status.success(),
        "dual completion+acceptance resolve must succeed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    with_store(&local, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(a_id).0,
            vec![format!("Peer criteria for {}", a_id.0)]
        );
        assert_eq!(
            read.completed_acceptance_and_bindings(b_id).0,
            vec!["Reconciled B criteria"]
        );
        read.assert_healthy();
    });
    let tip = remote_tip(&remote);
    let msg = String::from_utf8(data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%B", &tip],
    ))
    .unwrap();
    let ff_line = msg
        .lines()
        .find(|line| line.starts_with("Engram-Completion-Fast-Forward-v1:"))
        .unwrap_or_default();
    let acc_line = msg
        .lines()
        .find(|line| line.starts_with("Engram-Acceptance-Choices-v1:"))
        .unwrap_or_default();
    assert!(
        ff_line.contains(&a_id.0.to_string())
            && ff_line.contains(&b_id.0.to_string())
            && acc_line.contains(&a_id.0.to_string())
            && acc_line.contains(&b_id.0.to_string()),
        "expected both completion and acceptance markers covering both tasks:\n{msg}"
    );
}

fn verify_divergent_blockers_preserve_acceptance_and_fallback_completion(
    snapshot: &test_support::DirSnapshot,
    base_tip: &str,
    z_ref: &str,
    ids: (engram::WorkId, engram::WorkId, engram::WorkId),
    docs: (&Value, &Value, &Value),
) {
    let (y_id, z_id, w_id) = ids;
    let (base_z, base_w, peer_y) = docs;
    // Variant A: acceptance refusal + one-sided unsupported `kind` blocker on Z.
    // Variant B: whole-document validation error on Z + one-sided acceptance on Y.
    // Variant A2: acceptance refusal + completed-task prerequisite / decision edit on W.
    for (label, blocker_id, touch_z_locally, bad_blocker, clean_blocker) in [
        (
            "admission-kind-blocker",
            z_id,
            false,
            {
                let mut z = base_z.clone();
                z["kind"] = serde_json::json!("bug");
                z
            },
            base_z.clone(),
        ),
        (
            "completed-prereq-blocker",
            w_id,
            false,
            {
                let mut w = base_w.clone();
                w["prerequisites"] = serde_json::json!([z_id.0]);
                w
            },
            base_w.clone(),
        ),
        (
            "retained-decision-blocker",
            w_id,
            false,
            {
                let mut w = base_w.clone();
                w["decisions"] = serde_json::json!([]);
                w
            },
            base_w.clone(),
        ),
        (
            "whole-document-validation-blocker",
            z_id,
            true,
            {
                let mut z = base_z.clone();
                z["acceptance_bindings"] = serde_json::json!([
                    { "criterion": 9, "requirement": { "check_kind": "test" } }
                ]);
                z
            },
            {
                let mut z = base_z.clone();
                z["title"] = serde_json::json!("Local Z title");
                z
            },
        ),
    ] {
        let run_dir = test_support::temp_home().unwrap();
        let (local, peer, _remote) = restore_hosts(run_dir.path(), snapshot);
        if touch_z_locally {
            local.work(&["update", z_ref, "--title", "Local Z title"]);
        }
        let mut peer_w_comp = base_w.clone();
        peer_w_comp["completion"]["actor"]["actor_id"] =
            serde_json::json!("peer/whole-doc-fallback");
        let with_fallback_comp = label == "whole-document-validation-blocker";
        let overrides: Vec<(engram::WorkId, &Value)> = if with_fallback_comp {
            vec![
                (y_id, peer_y),
                (blocker_id, &bad_blocker),
                (w_id, &peer_w_comp),
            ]
        } else {
            vec![(y_id, peer_y), (blocker_id, &bad_blocker)]
        };
        commit_task_overrides_to_remote(
            &peer,
            base_tip,
            &overrides,
            &format!("Peer acceptance + {label}"),
        );
        let cmp_open = run_dir.path().join("cmp-open");
        let opened = plain_sync(
            &local,
            &[
                "--require-full-apply",
                "--json",
                "--comparison-dir",
                cmp_open.to_str().unwrap(),
            ],
        );
        let open_err = String::from_utf8(opened.stderr).unwrap();
        assert!(!opened.status.success(), "{label}: {open_err}");
        let cid = conflict_id_from_stderr(&open_err);
        let open_rows: Vec<Value> =
            serde_json::from_slice(&fs::read(cmp_open.join("git_task_conflicts.json")).unwrap())
                .unwrap();
        assert!(
            open_rows
                .iter()
                .any(|r| r["task"] == blocker_id.0.to_string())
                && open_rows.iter().any(|r| {
                    r["task"] == y_id.0.to_string()
                        && r["reason"] == "completed_acceptance_conflict"
                        && r["field"] == "acceptance"
                })
                && (!with_fallback_comp
                    || open_rows.iter().any(|r| {
                        r["task"] == w_id.0.to_string()
                            && r["reason"] == "unsupported_fields"
                            && r["field"] == "completion"
                    })),
            "{label}: opening comparison must include blocker, typed Y, and any fallback completion: {open_rows:?}"
        );
        // Default redisplay without --comparison-dir must preserve BOTH rows
        // in git_task_conflicts= alongside the typed refusal(s).
        let redisplay = plain_sync(&local, &["--require-full-apply", "--json"]);
        let r_err = String::from_utf8(redisplay.stderr).unwrap();
        assert!(
            !redisplay.status.success()
                && r_err.contains("git_task_conflicts=[")
                && r_err.contains(&format!("\"task\":\"{}\"", blocker_id.0))
                && r_err.contains(&format!("\"task\":\"{}\"", y_id.0))
                && r_err.contains(&format!("task={}", y_id.0))
                && r_err.contains("code=completed_acceptance_conflict")
                && (!with_fallback_comp
                    || (r_err.contains(&format!("\"task\":\"{}\"", w_id.0))
                        && r_err.contains(&format!("{}(unsupported_fields:completion)", w_id.0)))),
            "{label}: default redisplay must preserve blocker, typed Y, and any fallback completion:\n{r_err}"
        );
        // Fix blocker back to valid `clean_blocker` and reconcile Y's acceptance.
        // When a fallback completion task W was selected, its conflict markers
        // must block resolve until the operator makes an explicit choice.
        let mut reconciled_y = peer_y.clone();
        reconciled_y["acceptance"] = serde_json::json!([format!("Reconciled {label}")]);
        write_conflict_task(&local, &cid, blocker_id, &clean_blocker);
        write_conflict_task(&local, &cid, y_id, &reconciled_y);
        if with_fallback_comp {
            let blocked = plain_sync(
                &local,
                &["--require-full-apply", "--json", "--resolve-conflict", &cid],
            );
            let blocked_err = String::from_utf8(blocked.stderr).unwrap();
            assert!(
                !blocked.status.success() && blocked_err.contains("conflict markers"),
                "{label}: unresolved fallback completion markers must block resolve:\n{blocked_err}"
            );
            write_conflict_task(&local, &cid, w_id, &peer_w_comp);
        }
        let resolved = plain_sync(
            &local,
            &["--require-full-apply", "--json", "--resolve-conflict", &cid],
        );
        assert!(
            resolved.status.success(),
            "{label}: resolve failed: {}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        with_store(&local, |read| {
            assert_eq!(
                read.completed_acceptance_and_bindings(y_id).0,
                vec![format!("Reconciled {label}")]
            );
            read.assert_healthy();
        });
        if with_fallback_comp {
            assert_eq!(
                sync_task_file(&local, w_id)["completion"]["actor"]["actor_id"],
                serde_json::json!("peer/whole-doc-fallback")
            );
        }
    }
}

fn verify_same_task_fast_forward_blockers_preserve_all_classifications(
    snapshot: &test_support::DirSnapshot,
    y_id: engram::WorkId,
    z_id: engram::WorkId,
) {
    // Fast-forward on the SAME completed task Y changing independent
    // blocker(s) (`kind`, `prerequisites`, BOTH `kind` and `prerequisites`, or
    // `decisions`) alongside `acceptance` (with completion identity unchanged)
    // must classify every blocker, render all reason and field labels across
    // opening AND redisplay, and settle in one resolve+resume once the
    // blockers are restored.
    for (label, mutations, expected_code, expected_field) in [
        (
            "same-task-ff-kind",
            vec![("kind", serde_json::json!("bug"))],
            "unsupported_fields,completed_acceptance_conflict",
            "kind,acceptance",
        ),
        (
            "same-task-ff-prereq",
            vec![("prerequisites", serde_json::json!([z_id.0]))],
            "restored_completion,completed_acceptance_conflict",
            "relations,acceptance",
        ),
        (
            "same-task-ff-kind-and-prereq",
            vec![
                ("kind", serde_json::json!("bug")),
                ("prerequisites", serde_json::json!([z_id.0])),
            ],
            "unsupported_fields,restored_completion,completed_acceptance_conflict",
            "kind,relations,acceptance",
        ),
        (
            "same-task-ff-decision-removal",
            vec![("decisions", serde_json::json!([]))],
            "decision_removal,completed_acceptance_conflict",
            "acceptance",
        ),
    ] {
        let ff_dir = test_support::temp_home().unwrap();
        let (local, _peer, _remote) = restore_hosts(ff_dir.path(), snapshot);
        // Export local's U edit first so the peer commit is a strict fast-forward.
        run_sync(&local, &[]);
        let ff_base = sync_head(&local);
        let mut ff_y = sync_task_file(&local, y_id);
        for (field, value) in mutations {
            ff_y[field] = value;
        }
        ff_y["acceptance"] = serde_json::json!([format!("Peer {label} criteria")]);
        commit_task_overrides_to_remote(
            &local,
            &ff_base,
            &[(y_id, &ff_y)],
            &format!("Same-task FF {label} + completed acceptance"),
        );
        let opened = plain_sync(&local, &["--require-full-apply", "--json"]);
        let open_err = String::from_utf8(opened.stderr).unwrap();
        let assert_both = |phase: &str, err: &str| {
            assert!(
                err.contains("git_task_conflicts=[")
                    && err.contains(&format!("task={}", y_id.0))
                    && err.contains(&format!("code={expected_code}"))
                    && err.contains(&format!("field={expected_field}"))
                    && err.contains(&format!("\"reason\":\"{expected_code}\""))
                    && err.contains(&format!("\"field\":\"{expected_field}\"")),
                "{label} ({phase}): must preserve all blocker and acceptance classifications:\n{err}"
            );
        };
        assert!(!opened.status.success(), "{label}: {open_err}");
        assert_both("opening", &open_err);
        let redisplay = plain_sync(&local, &["--require-full-apply", "--json"]);
        let redisplay_err = String::from_utf8(redisplay.stderr).unwrap();
        assert!(!redisplay.status.success(), "{label}: {redisplay_err}");
        assert_both("redisplay", &redisplay_err);
        let cid = conflict_id_from_stderr(&open_err);
        let mut fixed_y = sync_task_file(&local, y_id);
        fixed_y["acceptance"] = serde_json::json!([format!("Reconciled {label} criteria")]);
        write_conflict_task(&local, &cid, y_id, &fixed_y);
        let resolved = plain_sync(
            &local,
            &["--require-full-apply", "--json", "--resolve-conflict", &cid],
        );
        assert!(
            resolved.status.success(),
            "{label} resolve failed: {}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        with_store(&local, |read| {
            assert_eq!(
                read.completed_acceptance_and_bindings(y_id).0,
                vec![format!("Reconciled {label} criteria")]
            );
            read.assert_healthy();
        });
    }
}

#[test]
fn mixed_acceptance_and_other_validation_blockers_preserve_opening_and_redisplay_rows() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _remote) = new_hosts(fixture.path());
    let y_ref = local.add_ref("Completed acceptance task Y");
    let z_ref = local.add_ref("Other blocker task Z");
    let w_ref = local.add_ref("Completed relation blocker W");
    let u_ref = local.add_ref("Local divergent task U");
    local.work(&["update", &y_ref, "--accept", "Base Y criteria"]);
    local.work(&["claim", &y_ref]);
    local.work(&["note", &y_ref, "Retained Y decision", "--decision"]);
    local.work(&["done", &y_ref, "Completed Y"]);
    local.work(&["claim", &w_ref]);
    local.work(&["note", &w_ref, "Retained W decision", "--decision"]);
    local.work(&["done", &w_ref, "Completed W"]);
    publish_seed(&local, &peer, false);
    for host in [&local, &peer] {
        start_at_confirmed_head(host);
    }
    let [y_id, z_id, w_id] = sync_task_ids(
        &local,
        [
            "Completed acceptance task Y",
            "Other blocker task Z",
            "Completed relation blocker W",
        ],
    );
    let base_tip = sync_head(&peer);
    let base_z = sync_task_file(&peer, z_id);
    let base_w = sync_task_file(&peer, w_id);
    let mut peer_y = sync_task_file(&peer, y_id);
    peer_y["acceptance"] = serde_json::json!(["Peer Y criteria"]);
    local.work(&["update", &u_ref, "--title", "Local divergent U title"]);
    let snapshot = test_support::DirSnapshot::capture(fixture.path());

    verify_divergent_blockers_preserve_acceptance_and_fallback_completion(
        &snapshot,
        &base_tip,
        &z_ref,
        (y_id, z_id, w_id),
        (&base_z, &base_w, &peer_y),
    );
    verify_same_task_fast_forward_blockers_preserve_all_classifications(&snapshot, y_id, z_id);
    verify_fast_forward_peer_reopen_keeps_acceptance_editor_open(&snapshot, y_id, w_id);
}

fn verify_fast_forward_peer_reopen_keeps_acceptance_editor_open(
    snapshot: &test_support::DirSnapshot,
    y_id: engram::WorkId,
    w_id: engram::WorkId,
) {
    // Peer fast-forward that edits acceptance on completed task Y and reopens
    // completed task W (Completed -> Open, removing completion) must keep W as
    // an ordinary unsupported_fields (lifecycle,completion) blocker and still
    // open the conflict editor for Y.
    let ff_dir = test_support::temp_home().unwrap();
    let (local, _peer, _remote) = restore_hosts(ff_dir.path(), snapshot);
    run_sync(&local, &[]);
    let ff_base = sync_head(&local);
    let mut ff_y = sync_task_file(&local, y_id);
    ff_y["acceptance"] = serde_json::json!(["Peer FF criteria alongside reopen"]);
    let base_w = sync_task_file(&local, w_id);
    let mut reopened_w = base_w.clone();
    reopened_w["lifecycle"] = serde_json::json!("open");
    reopened_w["completion"] = serde_json::Value::Null;
    commit_task_overrides_to_remote(
        &local,
        &ff_base,
        &[(y_id, &ff_y), (w_id, &reopened_w)],
        "Peer FF completed acceptance on Y + reopen on completed W",
    );

    let opened = plain_sync(&local, &["--require-full-apply", "--json"]);
    let open_err = String::from_utf8(opened.stderr).unwrap();
    assert!(!opened.status.success(), "{open_err}");
    let cid = conflict_id_from_stderr(&open_err);
    let assert_both = |phase: &str, err: &str| {
        assert!(
            err.contains("git_task_conflicts=[")
                && err.contains(&format!("task={}", y_id.0))
                && err.contains("code=completed_acceptance_conflict")
                && err.contains(&format!("\"task\":\"{}\"", w_id.0))
                && err.contains("\"reason\":\"unsupported_fields\"")
                && err.contains("\"field\":\"lifecycle,completion\""),
            "ff-peer-reopen ({phase}): must open editor for Y and keep W as lifecycle,completion blocker:\n{err}"
        );
    };
    assert_both("opening", &open_err);
    let redisplay = plain_sync(&local, &["--require-full-apply", "--json"]);
    let redisplay_err = String::from_utf8(redisplay.stderr).unwrap();
    assert!(!redisplay.status.success(), "{redisplay_err}");
    assert_both("redisplay", &redisplay_err);

    // Restore W to its completed state, reconcile Y's acceptance, and resume.
    let mut reconciled_y = ff_y.clone();
    reconciled_y["acceptance"] = serde_json::json!(["Reconciled Y after peer reopen"]);
    write_conflict_task(&local, &cid, w_id, &base_w);
    write_conflict_task(&local, &cid, y_id, &reconciled_y);
    let resolved = plain_sync(
        &local,
        &["--require-full-apply", "--json", "--resolve-conflict", &cid],
    );
    assert!(
        resolved.status.success(),
        "ff-peer-reopen resolve failed: {}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    with_store(&local, |read| {
        assert_eq!(
            read.completed_acceptance_and_bindings(y_id).0,
            vec!["Reconciled Y after peer reopen"]
        );
        read.assert_healthy();
    });
    assert_eq!(sync_task_file(&local, w_id)["lifecycle"], "completed");
}

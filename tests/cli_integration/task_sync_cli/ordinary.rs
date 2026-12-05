use super::*;

fn sync_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
    })
}

fn run_sync(host: &Host, extra: &[&str]) -> Value {
    let mut no_push = false;
    let mut include_memories = false;
    let mut origin_machine = None;
    let mut remote = "origin";
    let mut branch = "engram-data";
    let mut index = 0;
    let mut supported = true;
    while index < extra.len() {
        match extra[index] {
            "--no-push" => {
                no_push = true;
                index += 1;
            }
            "--include-memories" => {
                include_memories = true;
                index += 1;
            }
            "--origin-machine" if index + 1 < extra.len() => {
                origin_machine = Some(extra[index + 1]);
                index += 2;
            }
            "--remote" if index + 1 < extra.len() => {
                remote = extra[index + 1];
                index += 2;
            }
            "--branch" if index + 1 < extra.len() => {
                branch = extra[index + 1];
                index += 2;
            }
            _ => {
                supported = false;
                break;
            }
        }
    }
    if supported {
        let receipt = sync_runtime()
            .block_on(host.service().sync_task_folder_with_comparisons(
                &host.marker,
                &engram::work_service::FolderSyncOptions {
                    remote,
                    branch,
                    origin_machine,
                    no_push,
                    include_memories,
                },
                |_| {},
                None,
            ))
            .unwrap_or_else(|error| panic!("in-process sync {extra:?} failed: {error:#}"));
        assert!(
            receipt.held_tasks.is_empty(),
            "in-process sync {extra:?} had held tasks: {:?}",
            receipt.held_tasks
        );
        return serde_json::to_value(&receipt).unwrap();
    }
    let output = ordinary_sync_output(host, extra);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "sync {extra:?}: {stderr}");
    assert!(stderr.contains("development no-op"), "{stderr}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ordinary_sync_output(host: &Host, extra: &[&str]) -> Output {
    command(&host.home, &host.marker)
        .args([
            "task-sync",
            "--actor-id",
            "operator",
            "--session-id",
            "sync-operator",
            "sync",
            "--json",
        ])
        .args(extra)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            host.checkout().join(".gitconfig-absent"),
        )
        .output()
        .unwrap()
}

fn enrolled_hosts(root: &Path, export_flags: &[&str]) -> (Host, Host, std::path::PathBuf) {
    let local = Host::new(root, "local");
    let peer = Host::new(root, "peer");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare"]);
    for host in [&local, &peer] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }

    local.work(&["add", "Shared task"]);
    assert_eq!(local.receipt("export", export_flags)["route"], "bootstrap");
    local.commit("Seed shared tasks");
    // The first publisher enrolls by confirming its own committed export.
    assert_eq!(local.receipt("import", &[])["route"], "unchanged");
    let seed = local.head();
    let published = run_sync(&local, &[]);
    assert_eq!(published["pushed"], true);
    let remote_tip = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(remote_tip).unwrap().trim(), seed);
    assert_eq!(local.head(), seed);
    peer.merge_from(&local);
    peer.receipt("import", &["--empty-basis"]);
    (local, peer, remote)
}

fn memory_body(host: &Host, key: &str) -> String {
    let receipt = host
        .verbs()
        .memories(
            &engram::verbs::MemoriesInput {
                query: Some(key.into()),
                full: true,
                ..engram::verbs::MemoriesInput::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    receipt.value["body"].as_str().unwrap().to_owned()
}

fn title_ref(host: &Host, work_ref: &str) -> String {
    host.verbs()
        .show_records(
            work_ref,
            &engram::verbs::ShowInput::default(),
            chrono::Utc::now(),
        )
        .unwrap()
        .value["status"]["work"]["title"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn remote_tip(remote: &Path) -> String {
    let output = data_worktree::git(remote, &["rev-parse", "refs/heads/engram-data"]);
    String::from_utf8(output).unwrap().trim().to_owned()
}

fn retained_planning_hosts(
    root: &Path,
    include_memories: bool,
) -> (
    Host,
    Host,
    std::path::PathBuf,
    engram::WorkId,
    engram::WorkId,
) {
    let (local, peer, remote) = enrolled_hosts(root, &[]);
    let folder_id = |host: &Host, title: &str| {
        fs::read_dir(host.folder().join("tasks"))
            .unwrap()
            .map(|entry| {
                let bytes = fs::read(entry.unwrap().path()).unwrap();
                serde_json::from_slice::<engram::task_sync::TaskDocument>(&bytes).unwrap()
            })
            .find(|task| task.title == title)
            .unwrap()
            .id
    };
    let parent = folder_id(&local, "Shared task").0.to_string();
    local.work(&["add", "Held", "--under", &parent]);
    local.work(&["add", "Sibling", "--under", &parent]);
    let flags: &[&str] = if include_memories {
        &["--include-memories"]
    } else {
        &[]
    };
    assert_eq!(run_sync(&local, flags)["pushed"], true);
    run_sync(&peer, &[]);
    let held = folder_id(&local, "Held");
    let sibling = folder_id(&local, "Sibling");
    local.work(&["claim", &held.0.to_string()]);
    // Share the claim's activity before the peer edits the task, so that
    // receiving its edit fast-forwards the data branch to the held commit.
    run_sync(&local, &[]);
    run_sync(&peer, &[]);
    assert_eq!(local.head(), peer.head());
    peer.work(&["update", &held.0.to_string(), "--title", "Held on peer"]);
    peer.work(&[
        "update",
        &held.0.to_string(),
        "--after",
        &sibling.0.to_string(),
    ]);
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let first = ordinary_sync_output(&local, &[]);
    let error = String::from_utf8_lossy(&first.stderr);
    assert!(
        !first.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(first.stdout, b"");
    assert_eq!(local.head(), remote_tip(&remote));
    assert_eq!(local.title(held), "Held");
    (local, peer, remote, held, sibling)
}

#[test]
fn one_command_preserves_retained_planning_while_advancing_with_memories_push_and_no_push() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote, held, sibling) = retained_planning_hosts(fixture.path(), true);
    let held_ref = held.0.to_string();
    let sibling_ref = sibling.0.to_string();
    let held_file = format!(".engram/tasks/{held_ref}.json");
    let held_bytes = fs::read(local.data().join(&held_file)).unwrap();
    assert_eq!(held_bytes, fs::read(peer.data().join(&held_file)).unwrap());

    // Phase 1: ordinary push advances and publishes sibling and memory edits to
    // the remote while keeping the held task bytes untouched.
    let peer_task_push = peer.add_ref("Unrelated peer advance");
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let peer_tip_push = remote_tip(&remote);

    local.work(&["update", &sibling_ref, "--title", "Local sibling pushed"]);
    let independent_push = local.add_ref("Independent pushed task");
    local.work(&["remember", "Independent rule", "--key", "independent-rule"]);
    let output = ordinary_sync_output(&local, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!("Task {held_ref} still held:")),
        "{stderr}"
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let local_tip = local.head();
    assert_ne!(local_tip, peer_tip_push);
    assert_eq!(remote_tip(&remote), local_tip);
    assert_eq!(receipt["pushed"], true);
    assert_eq!(receipt["local_head"], local_tip);
    assert_eq!(receipt["remote_head"], local_tip.as_str());
    let held_tasks = receipt["held_tasks"].as_array().unwrap();
    assert_eq!(held_tasks.len(), 1, "{receipt}");
    assert_eq!(held_tasks[0]["task"], held_ref);
    assert_eq!(held_tasks[0]["status"], "held");
    assert_eq!(held_tasks[0]["reason"], "active_run");
    assert_eq!(fs::read(local.data().join(&held_file)).unwrap(), held_bytes);
    assert_eq!(local.title(held), "Held");
    assert_eq!(local.title(sibling), "Local sibling pushed");
    assert_eq!(title_ref(&local, &peer_task_push), "Unrelated peer advance");

    assert_eq!(run_sync(&peer, &[])["pushed"], false);
    assert_eq!(peer.title(sibling), "Local sibling pushed");
    assert_eq!(memory_body(&peer, "independent-rule"), "Independent rule");

    let retry = ordinary_sync_output(&local, &[]);
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(
        !retry.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(retry.stdout, b"");
    assert_eq!(local.head(), local_tip);
    assert_eq!(remote_tip(&remote), local_tip);

    // Phase 2: --no-push advances local planning and memories while retaining
    // the held task and leaving the remote tip unchanged.
    let peer_task_no_push = peer.add_ref("Second peer advance");
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let peer_tip = remote_tip(&remote);

    local.work(&["update", &sibling_ref, "--title", "Local sibling no-push"]);
    let independent_no_push = local.add_ref("Independent no-push task");
    local.work(&[
        "remember",
        "Independent rule no-push",
        "--key",
        "independent-rule",
        "--revise",
    ]);
    let output = ordinary_sync_output(&local, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!("Task {held_ref} still held:")),
        "{stderr}"
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let local_tip = local.head();
    assert_ne!(local_tip, peer_tip);
    assert_eq!(remote_tip(&remote), peer_tip);
    assert_eq!(receipt["pushed"], false);
    assert_eq!(receipt["local_head"], local_tip);
    assert_eq!(receipt["remote_head"], peer_tip.as_str());
    let held_tasks = receipt["held_tasks"].as_array().unwrap();
    assert_eq!(held_tasks.len(), 1, "{receipt}");
    assert_eq!(held_tasks[0]["task"], held_ref);
    assert_eq!(held_tasks[0]["status"], "held");
    assert_eq!(held_tasks[0]["reason"], "active_run");
    assert_eq!(fs::read(local.data().join(&held_file)).unwrap(), held_bytes);
    assert_eq!(local.title(held), "Held");
    assert_eq!(local.title(sibling), "Local sibling no-push");
    assert_eq!(title_ref(&local, &peer_task_no_push), "Second peer advance");

    let retry = ordinary_sync_output(&local, &["--no-push"]);
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(
        !retry.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(retry.stdout, b"");
    assert_eq!(local.head(), local_tip);
    assert_eq!(remote_tip(&remote), peer_tip);

    // Phase 3: releasing the held claim directly from the unpublished --no-push
    // tip applies the peer edit and publishes the retained --no-push sibling,
    // independent task, and memory revision to the peer.
    local.work(&[
        "update",
        &held_ref,
        "--release",
        "--reason",
        "Finish local work",
    ]);
    let completed = run_sync(&local, &[]);
    assert!(completed.get("held_tasks").is_none(), "{completed}");
    assert_eq!(local.title(held), "Held on peer");
    assert_eq!(local.title(sibling), "Local sibling no-push");
    assert_eq!(fs::read(local.data().join(&held_file)).unwrap(), held_bytes);
    run_sync(&peer, &[]);
    assert_eq!(peer.title(sibling), "Local sibling no-push");
    assert_eq!(
        title_ref(&peer, &independent_push),
        "Independent pushed task"
    );
    assert_eq!(
        title_ref(&peer, &independent_no_push),
        "Independent no-push task"
    );
    assert_eq!(
        memory_body(&peer, "independent-rule"),
        "Independent rule no-push"
    );
}

#[test]
fn one_command_keeps_the_comparison_for_a_retained_task_edited_on_both_hosts() {
    let fixture = test_support::temp_home().unwrap();
    let (local, _, remote, held, _) = retained_planning_hosts(fixture.path(), true);
    let held_ref = held.0.to_string();
    let tip = remote_tip(&remote);
    local.work(&["update", &held_ref, "--title", "Local  title"]);
    local.add_ref("Independent change");

    let plain = command(&local.home, &local.marker)
        .args(["task-sync", "sync", "--no-push"])
        .output()
        .unwrap();
    assert!(!plain.status.success(), "{plain:?}");
    let error = String::from_utf8(plain.stderr).unwrap();
    let (_, inline) = error.split_once("task_text_overlaps=").unwrap();
    // The CLI prints retry instructions after the inline JSON value.
    let inline: Vec<Value> =
        serde::Deserialize::deserialize(&mut serde_json::Deserializer::from_str(inline)).unwrap();
    assert_eq!(inline.len(), 1);
    assert_eq!(inline[0]["task"], held_ref);
    assert_eq!(inline[0]["local"]["title"], "Local  title");
    assert_eq!(inline[0]["incoming"]["title"], "Held on peer");

    let directory = fixture.path().join("comparison");
    let output = ordinary_sync_output(&local, &["--comparison-dir", directory.to_str().unwrap()]);
    assert!(!output.status.success(), "{output:?}");
    let manifest = directory.join(&tip).join("resolution.json");
    let comparison: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    assert_eq!(comparison["overlaps"], serde_json::json!(inline));
    assert_eq!(remote_tip(&remote), tip);
    assert_eq!(local.head(), tip);
    assert_eq!(local.title(held), "Local  title");
}

#[test]
fn one_command_retries_a_rejected_partial_push_with_the_same_held_bytes() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote, held, sibling) = retained_planning_hosts(root, false);
    let pending = local.task_file(held);
    let peer_task = peer.add_ref("Peer at first push");
    run_sync(&peer, &["--no-push"]);
    advance_remote_on_first_push(root, &local, &peer, None);
    local.work(&["update", &sibling.0.to_string(), "--title", "Local sibling"]);

    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["pushed"], true);
    assert_eq!(receipt["held_tasks"][0]["task"], held.0.to_string());
    assert_eq!(remote_tip(&remote), local.head());
    assert_eq!(
        fs::read_to_string(root.join("receive-count"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(local.task_file(held), pending);
    assert_eq!(local.title(held), "Held");
    assert_eq!(title_ref(&local, &peer_task), "Peer at first push");
}

#[test]
fn one_command_opts_in_then_exchanges_memories_without_a_flag() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path(), &[]);
    let seed = peer.head();
    peer.work(&["add", "Peer task before memory opt-in"]);
    assert_eq!(run_sync(&peer, &["--no-push"])["pushed"], false);
    let task_only_tip = peer.head();
    local.work(&["remember", "First rule", "--key", "rule"]);
    assert_eq!(run_sync(&local, &["--include-memories"])["pushed"], true);
    let enabled_tip = local.head();
    assert_ne!(enabled_tip, seed);
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let parents = data_worktree::git(&peer.data(), &["show", "-s", "--format=%P", "HEAD"]);
    let parents = String::from_utf8(parents).unwrap();
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [task_only_tip.as_str(), enabled_tip.as_str()]
    );
    let envelope: Value =
        serde_json::from_slice(&fs::read(peer.folder().join("project.json")).unwrap()).unwrap();
    assert_eq!(
        envelope["memory_profile"],
        engram::task_sync::memories::FORMAT
    );
    assert_eq!(memory_body(&peer, "rule"), "First rule");
    assert_eq!(run_sync(&local, &[])["pushed"], false);
    assert_eq!(peer.head(), local.head());

    local.work(&["remember", "Revised rule", "--key", "rule", "--revise"]);
    let task = local.add_ref("Task with a memory edit");
    assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);
    let local_tip = local.head();
    assert_eq!(remote_tip(&remote), peer.head());
    assert_ne!(local_tip, peer.head());

    peer.work(&["remember", "Peer rule", "--key", "peer-rule"]);
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let peer_tip = peer.head();

    assert_eq!(run_sync(&local, &[])["pushed"], true);
    let parents = data_worktree::git(&local.data(), &["show", "-s", "--format=%P", "HEAD"]);
    let parents = String::from_utf8(parents).unwrap();
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [local_tip.as_str(), peer_tip.as_str()]
    );
    assert_eq!(memory_body(&local, "peer-rule"), "Peer rule");
    assert_eq!(run_sync(&peer, &[])["pushed"], false);
    assert_eq!(memory_body(&peer, "rule"), "Revised rule");
    assert_eq!(title_ref(&peer, &task), "Task with a memory edit");
    assert_eq!(peer.head(), local.head());
    assert_eq!(remote_tip(&remote), local.head());
}

fn conflict_with_memory_enablement(
    root: &Path,
) -> (Host, Host, std::path::PathBuf, engram::WorkId, String) {
    let (local, peer, remote) = enrolled_hosts(root, &[]);
    let task = directory::read_folder(&local.folder()).unwrap().tree.tasks[0].id;
    let task_ref = task.0.to_string();
    local.work(&["update", &task_ref, "--title", "Local change"]);
    run_sync(&local, &["--no-push"]);
    peer.work(&["update", &task_ref, "--title", "Peer change"]);
    peer.work(&["remember", "Keep the peer's rule", "--key", "peer-rule"]);
    run_sync(&peer, &["--include-memories"]);
    let enabled_tip = peer.head();
    assert!(peer.folder().join("memories/peer-rule/head.json").is_file());

    let output = ordinary_sync_output(&local, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("the data merge has conflicts"), "{stderr}");
    (local, peer, remote, task, enabled_tip)
}

#[test]
fn one_command_reports_the_unmerged_task_stages_and_keeps_the_git_merge() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = enrolled_hosts(fixture.path(), &[]);
    let task = directory::read_folder(&local.folder()).unwrap().tree.tasks[0].id;
    let task_ref = task.0.to_string();
    let path = format!(".engram/tasks/{task_ref}.json");
    let base = fs::read_to_string(local.data().join(&path)).unwrap();
    let local_title = "Local  change résumé\u{7f}";
    local.work(&["update", &task_ref, "--title", local_title]);
    peer.git(&["rm", "--", &path]);
    peer.commit("Remove the shared task");
    push(&peer);
    let peer_tip = peer.head();

    let output = ordinary_sync_output(&local, &["--no-push"]);
    let refusal = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{refusal}");
    let (_, details) = refusal.split_once("git_task_conflicts=").unwrap();
    assert!(details.contains("Local  change"));
    assert!(!details.contains('\u{7f}'));
    let local_stage = data_worktree::git(&local.data(), &["show", &format!(":2:{path}")]);
    let local_text = String::from_utf8(local_stage).unwrap();
    let parsed: Value = serde_json::from_str(&local_text).unwrap();
    assert_eq!(parsed["title"], local_title);
    let conflicts: Value = serde_json::from_str(details).unwrap();
    assert_eq!(
        conflicts,
        serde_json::json!([{
            "task": task_ref,
            "base": base,
            "local": local_text,
            "incoming": null
        }])
    );

    let local_tip = local.head();
    let merge_head = data_worktree::git(&local.data(), &["rev-parse", "MERGE_HEAD"]);
    assert_eq!(String::from_utf8(merge_head).unwrap().trim(), peer_tip);
    local.git(&[
        "restore",
        "--source=HEAD",
        "--staged",
        "--worktree",
        "--",
        &path,
    ]);
    local.commit("Resolve the task by keeping the local file");
    let parents = data_worktree::git(&local.data(), &["show", "-s", "--format=%P", "HEAD"]);
    assert_eq!(
        String::from_utf8(parents)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        [local_tip.as_str(), peer_tip.as_str()]
    );
    assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);
    assert_eq!(local.title(task), local_title);
}

fn resolve_conflict_with_local_memories(local: &Host, task: engram::WorkId, envelope_from: &str) {
    local.git(&[
        "restore",
        "--source=HEAD",
        "--staged",
        "--worktree",
        "--",
        ".engram/memories",
        &format!(".engram/tasks/{}.json", task.0),
    ]);
    local.git(&[
        "restore",
        "--source",
        envelope_from,
        "--staged",
        "--worktree",
        "--",
        ".engram/project.json",
    ]);
    local.commit("Resolve the sync conflict with the local memory files");
}

#[test]
fn one_command_refuses_to_publish_a_merge_that_drops_the_memory_profile() {
    let fixture = test_support::temp_home().unwrap();
    let (local, _, remote, task, enabled_tip) = conflict_with_memory_enablement(fixture.path());
    resolve_conflict_with_local_memories(&local, task, "HEAD");
    let merged = local.head();
    let parents = data_worktree::git(&local.data(), &["show", "-s", "--format=%P", "HEAD"]);
    let parents = String::from_utf8(parents).unwrap();
    assert_eq!(
        parents.split_whitespace().nth(1),
        Some(enabled_tip.as_str())
    );

    assert!(!local.folder().join("memories/peer-rule/head.json").exists());

    let output = ordinary_sync_output(&local, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("drops its memory profile"), "{stderr}");
    assert_eq!(local.head(), merged);
    assert_eq!(remote_tip(&remote), enabled_tip);
}

#[test]
fn one_command_stops_on_conflicting_memory_revisions_before_push() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path(), &[]);
    local.work(&["remember", "Common rule", "--key", "rule"]);
    local.work(&["remember", "Temporary rule", "--key", "retiring-rule"]);
    run_sync(&local, &["--include-memories"]);
    run_sync(&peer, &[]);

    let project = ProjectId(PROJECT.into());
    let prior_revision = SqliteStore::open(project_database_path(&local.home, &project))
        .unwrap()
        .project_memory_sync_head(&project, "retiring-rule")
        .unwrap()
        .unwrap();
    local.work(&["remember", "Local revision", "--key", "rule", "--revise"]);
    peer.work(&["remember", "Peer revision", "--key", "rule", "--revise"]);
    peer.work(&["forget", "retiring-rule"]);
    run_sync(&peer, &[]);
    let published = peer.head();

    let output = ordinary_sync_output(&local, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("the data merge has conflicts"), "{stderr}");
    let unmerged = data_worktree::git(&local.data(), &["diff", "--name-only", "--diff-filter=U"]);
    assert!(
        String::from_utf8(unmerged)
            .unwrap()
            .lines()
            .any(|path| path == ".engram/memories/rule/head.json")
    );
    assert_eq!(remote_tip(&remote), published);

    // Accepting the peer's files in Git still leaves two distinct native
    // revisions. The memory import must also stop sync, including on retry.
    local.git(&[
        "restore",
        "--source",
        &published,
        "--staged",
        "--worktree",
        "--",
        ".engram/memories/rule",
    ]);
    local.git(&[
        "restore",
        "--source=HEAD",
        "--staged",
        "--worktree",
        "--",
        ".engram/project.json",
    ]);
    local.commit("Keep the peer's memory history in the merge");
    let merged = local.head();
    let retirement =
        format!("Retired project memory `retiring-rule` with local revisions {prior_revision}");
    for (options, first_import) in [(&["--no-push"][..], true), (&[][..], false)] {
        let output = ordinary_sync_output(&local, options);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("did not apply these memories"), "{stderr}");
        assert!(stderr.contains("memory histories diverge"), "{stderr}");
        assert!(
            stderr.contains("Rerun your original `engram task-sync sync`"),
            "{stderr}"
        );
        assert!(!stderr.contains("engram task-sync import"), "{stderr}");
        assert_eq!(stderr.contains(&retirement), first_import, "{stderr}");
        assert_eq!(local.head(), merged);
        assert_eq!(remote_tip(&remote), published);
        assert_eq!(memory_body(&local, "rule"), "Local revision");
        assert_eq!(memory_body(&peer, "rule"), "Peer revision");
    }
}

fn advance_remote_on_first_push(
    root: &Path,
    local: &Host,
    peer: &Host,
    edit_during_push: Option<engram::WorkId>,
) {
    local.git(&["remote", "set-url", "origin", "../data.git"]);
    let fixture_script = root.join("receive-pack.cjs");
    fs::write(&fixture_script, include_str!("receive-pack.cjs")).unwrap();
    fs::write(
        root.join("incoming.json"),
        serde_json::to_vec(&serde_json::json!({
            "checkout": peer.data(),
            "commit": peer.head(),
            "localEdit": edit_during_push.map(|task| serde_json::json!({
                "binary": env!("CARGO_BIN_EXE_engram"),
                "home": local.home,
                "marker": local.marker,
                "task": task.0.to_string(),
            })),
        }))
        .unwrap(),
    )
    .unwrap();
    let script_path = fixture_script
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .replace('\'', "'\\''");
    let receiver = format!("node '{script_path}'");
    local.git(&["config", "--local", "remote.origin.receivepack", &receiver]);
}

#[test]
fn one_command_refetches_after_a_rejected_push() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote) = enrolled_hosts(root, &[]);
    let seed = local.head();
    peer.work(&["add", "Peer task"]);
    peer.work(&["remember", "Peer rule", "--key", "peer-rule"]);
    let prepared = run_sync(&peer, &["--no-push", "--include-memories"]);
    assert_eq!(prepared["pushed"], false);
    let peer_tip = peer.head();
    assert_ne!(peer_tip, seed);
    advance_remote_on_first_push(root, &local, &peer, None);

    local.work(&["add", "Local task"]);
    local.work(&["remember", "Local rule", "--key", "local-rule"]);
    let result = run_sync(&local, &["--include-memories"]);
    assert_eq!(result["pushed"], true);
    assert_eq!(
        fs::read_to_string(root.join("receive-count"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let published = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(published).unwrap().trim(), local.head());
    let snapshot = engram::task_sync::git::read_task_snapshot(
        &remote,
        &ProjectId(PROJECT.into()),
        &local.head(),
    )
    .unwrap();
    assert!(snapshot.commit.parents.contains(&peer_tip));
    let titles = snapshot
        .tree
        .tasks
        .iter()
        .map(|task| task.title.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(titles, ["Local task", "Peer task", "Shared task"].into());
    let applied = snapshot
        .tree
        .tasks
        .iter()
        .find(|task| task.title == "Peer task")
        .unwrap();
    assert_eq!(local.title(applied.id), "Peer task");
    let local_task = snapshot
        .tree
        .tasks
        .iter()
        .find(|task| task.title == "Local task")
        .unwrap();
    let pulled = run_sync(&peer, &[]);
    assert_eq!(pulled["pushed"], false);
    assert_eq!(peer.head(), local.head());
    assert_eq!(peer.title(local_task.id), "Local task");
    assert_eq!(memory_body(&local, "peer-rule"), "Peer rule");
    assert_eq!(memory_body(&peer, "local-rule"), "Local rule");
}

#[test]
fn one_command_refuses_a_different_notes_profile_before_merging() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path(), &[]);
    let seed = local.head();
    let peer_envelope = peer.folder().join("project.json");
    let mut basis: Value = serde_json::from_slice(&fs::read(&peer_envelope).unwrap()).unwrap();
    basis["project"]["notes_included"] = true.into();
    basis["profile"]["include_notes"] = true.into();
    basis["profile"]["origin_machine"] = "peer".into();
    fs::write(peer_envelope, serde_json::to_vec_pretty(&basis).unwrap()).unwrap();
    peer.commit("Change the notes profile");
    peer.git(&["push", "origin", "HEAD:refs/heads/engram-data"]);

    local.work(&["add", "Local task"]);
    let output = ordinary_sync_output(&local, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("uses a different notes profile"),
        "{stderr}"
    );
    assert_ne!(local.head(), seed, "the local export was not committed");
    let parents = data_worktree::git(&local.data(), &["show", "-s", "--format=%P", "HEAD"]);
    assert_eq!(String::from_utf8(parents).unwrap().trim(), seed);
    let published = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(published).unwrap().trim(), peer.head());
}

#[test]
fn one_command_preserves_an_ignored_file_when_tips_diverge() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path(), &[]);
    let seed = local.head();
    let policy_path = local.folder().join(".gitattributes");
    assert!(!policy_path.exists());
    fs::write(peer.folder().join(".gitattributes"), "# remote policy\n").unwrap();
    peer.commit("Add incoming attributes");
    peer.git(&["push", "origin", "HEAD:refs/heads/engram-data"]);

    let exclude = local.checkout().join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let mut rules = fs::read_to_string(&exclude).unwrap_or_default();
    rules.push_str("\n/.engram/.gitattributes\n");
    fs::write(exclude, rules).unwrap();
    let contents = "# private policy\n";
    fs::write(&policy_path, contents).unwrap();
    local.git(&["check-ignore", "--", ".engram/.gitattributes"]);

    local.work(&["add", "Local task"]);
    let output = ordinary_sync_output(&local, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("set aside ignored local files under .engram"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(policy_path).unwrap(), contents);
    let parents = data_worktree::git(&local.data(), &["show", "-s", "--format=%P", "HEAD"]);
    assert_eq!(String::from_utf8(parents).unwrap().trim(), seed);
    let published = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(published).unwrap().trim(), peer.head());
}

#[test]
fn one_command_accepts_a_local_alias_after_a_notes_enabled_import() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = enrolled_hosts(fixture.path(), &NOTES_A);
    let seed = peer.head();
    assert_eq!(seed, local.head());

    let output = ordinary_sync_output(&peer, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("with --origin-machine"), "{stderr}");
    assert_eq!(peer.head(), seed);

    peer.work(&["add", "Peer task"]);
    let prepared = run_sync(&peer, &["--origin-machine", "host-b", "--no-push"]);
    assert_eq!(prepared["pushed"], false);
    assert_ne!(peer.head(), seed);
    let envelope = fs::read(peer.folder().join("project.json")).unwrap();
    let basis: Value = serde_json::from_slice(&envelope).unwrap();
    assert_eq!(basis["profile"]["origin_machine"], "host-b");

    let first_export = peer.head();
    let resumed = run_sync(&peer, &["--no-push"]);
    assert_eq!(resumed["pushed"], false);
    assert_eq!(peer.head(), first_export);
}

/// A host enrolled by confirming its own export, or by an import, resumes a
/// sync interrupted after it committed its next export: sync confirms that
/// commit and publishes it. A host whose folder was never imported or
/// confirmed is refused.
#[test]
fn one_command_resumes_a_committed_export_and_refuses_an_unenrolled_host() {
    for imported in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = enrolled_hosts(fixture.path(), &[]);
        let host = if imported { &peer } else { &local };
        host.work(&["add", "Next task"]);
        host.receipt("export", &[]);
        host.commit("Export the next task");
        let committed = host.head();
        let synced = run_sync(host, &[]);
        assert_eq!(synced["pushed"], true, "imported={imported}");
        let remote_tip = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
        assert_eq!(
            String::from_utf8(remote_tip).unwrap().trim(),
            committed,
            "imported={imported}"
        );
    }

    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let host = Host::new(root, "unenrolled");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare"]);
    host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    host.work(&["add", "Unpublished task"]);
    assert_eq!(host.receipt("export", &[])["route"], "bootstrap");
    host.commit("Commit an export nobody confirmed");
    let output = ordinary_sync_output(&host, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("enroll this host"), "{stderr}");
}

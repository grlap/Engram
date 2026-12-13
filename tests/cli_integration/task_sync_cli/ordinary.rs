use super::*;
use std::sync::OnceLock;

fn sync_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
    })
}

fn sync_head(host: &Host) -> String {
    let output = Command::new("git")
        .current_dir(host.checkout())
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/engram/data/engram-data^{commit}",
        ])
        .output()
        .unwrap();
    if output.status.success() {
        return String::from_utf8(output.stdout).unwrap().trim().to_owned();
    }
    host.head()
}

fn sync_file(host: &Host, path: &str) -> Vec<u8> {
    data_worktree::git(
        host.checkout(),
        &["show", &format!("{}:{path}", sync_head(host))],
    )
}

fn sync_task_file(host: &Host, id: engram::WorkId) -> Value {
    serde_json::from_slice(&sync_file(host, &format!(".engram/tasks/{}.json", id.0))).unwrap()
}

fn sync_task_id(host: &Host, title: &str) -> engram::WorkId {
    sync_task_ids(host, [title])[0]
}

fn sync_task_ids<const N: usize>(host: &Host, titles: [&str; N]) -> [engram::WorkId; N] {
    let snapshot = engram::task_sync::git::read_task_snapshot(
        host.checkout(),
        &ProjectId(PROJECT.into()),
        &sync_head(host),
    )
    .unwrap();
    titles.map(|title| {
        snapshot
            .tree
            .tasks
            .iter()
            .find(|task| task.title == title)
            .unwrap()
            .id
    })
}

fn conflict_id_from_stderr(stderr: &str) -> String {
    let (_, rest) = stderr
        .split_once("conflict_id=")
        .unwrap_or_else(|| panic!("missing conflict_id in stderr: {stderr}"));
    rest.split_whitespace().next().unwrap().to_owned()
}

fn run_sync(host: &Host, extra: &[&str]) -> Value {
    let mut no_push = false;
    let mut include_memories = false;
    let mut origin_machine = None;
    let mut remote = "origin";
    let mut branch = "engram-data";
    let mut resolve_conflict = None;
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
            "--resolve-conflict" if index + 1 < extra.len() => {
                resolve_conflict = Some(extra[index + 1]);
                index += 2;
            }
            _ => {
                supported = false;
                break;
            }
        }
    }
    if supported {
        let conflict_action = match resolve_conflict {
            Some(id) => engram::work_service::SyncConflictAction::Resolve(id),
            None => engram::work_service::SyncConflictAction::None,
        };
        let receipt = sync_runtime()
            .block_on(host.service().sync_task_folder_with_comparisons(
                &host.marker,
                &engram::work_service::FolderSyncOptions {
                    remote,
                    branch,
                    origin_machine,
                    no_push,
                    include_memories,
                    conflict_action,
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

type Hosts = (Host, Host, std::path::PathBuf);

fn confirmed_hosts(root: &Path) -> Hosts {
    static ENROLLED: OnceLock<test_support::DirSnapshot> = OnceLock::new();

    let snapshot = ENROLLED.get_or_init(|| {
        let seed = test_support::temp_home().unwrap();
        let (local, peer, _) = new_hosts(seed.path());
        local.work(&["add", "Shared task"]);
        publish_seed(&local, &peer, false);
        test_support::DirSnapshot::capture(seed.path())
    });
    restore_hosts(root, snapshot)
}

// Ordinary ref-only cases start at the exact commit already confirmed by
// export/import. The first-publish and interrupted-export cases exercise
// migration from an attached branch with no private ref.
fn start_at_confirmed_head(host: &Host) {
    host.git(&["update-ref", "refs/engram/data/engram-data", "HEAD"]);
}

fn enrolled_hosts(root: &Path) -> Hosts {
    let (local, peer, remote) = confirmed_hosts(root);
    start_at_confirmed_head(&local);
    start_at_confirmed_head(&peer);
    (local, peer, remote)
}

// Snapshots contain closed stores and repositories. Each test gets its own
// homes, linked worktrees and bare remote, even when the task IDs are shared.
fn restore_hosts(root: &Path, snapshot: &test_support::DirSnapshot) -> Hosts {
    snapshot.materialize(root);
    let local = Host::at(root, "local");
    let peer = Host::at(root, "peer");
    let remote = root.join("data.git");
    for host in [&local, &peer] {
        data_worktree::relink(host.checkout());
        host.git(&["remote", "set-url", "origin", remote.to_str().unwrap()]);
    }
    (local, peer, remote)
}

fn new_hosts(root: &Path) -> Hosts {
    let local = Host::new(root, "local");
    let peer = Host::new(root, "peer");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare", "--template="]);
    for host in [&local, &peer] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }

    (local, peer, remote)
}

// Publish the confirmed folder directly for scenarios starting from a shared
// history. Keep the first real sync to an empty remote in the cold cases.
fn publish_seed(local: &Host, peer: &Host, include_memories: bool) {
    let flags = memory_flags(include_memories);
    assert_eq!(local.receipt("export", flags)["route"], "bootstrap");
    local.commit("Seed shared tasks");
    assert_eq!(local.receipt("import", flags)["route"], "unchanged");
    push(local);
    peer.merge_from(local);
    if include_memories {
        peer.receipt("import", &["--empty-basis", "--include-memories"]);
    } else {
        peer.receipt("import", &["--empty-basis"]);
    }
    assert_eq!(local.head(), peer.head());
}

fn memory_flags(enabled: bool) -> &'static [&'static str] {
    if enabled {
        &["--include-memories"]
    } else {
        &[]
    }
}

// Only fixture preparation writes the attached peer branch. Confirm the
// actual exported bytes before publishing them to the test's bare remote.
fn publish_peer_edit(host: &Host, include_memories: bool, subject: &str) {
    let flags = memory_flags(include_memories);
    host.receipt("export", flags);
    host.commit(subject);
    assert_eq!(host.receipt("export", flags)["route"], "unchanged");
    start_at_confirmed_head(host);
    push(host);
}

fn first_publisher(root: &Path, export_flags: &[&str]) -> Hosts {
    let (local, peer, remote) = new_hosts(root);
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
    assert_eq!(sync_head(&local), seed);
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

type PlanningHosts = (
    Host,
    Host,
    std::path::PathBuf,
    engram::WorkId,
    engram::WorkId,
);

fn prepare_peer_edit(root: &Path, include_memories: bool) -> PlanningHosts {
    let (local, peer, remote) = new_hosts(root);
    let parent = local.add_ref("Shared task");
    let held_ref = local.add_ref_under("Held", Some(&parent));
    local.work(&["add", "Sibling", "--under", &parent]);
    // Publish the claim activity with the children. Both hosts must start
    // from the same commit so the peer's edit can fast-forward locally.
    local.work(&["claim", &held_ref]);
    publish_seed(&local, &peer, include_memories);
    start_at_confirmed_head(&local);
    let [held, sibling] = sync_task_ids(&local, ["Held", "Sibling"]);
    peer.work(&["update", &held.0.to_string(), "--title", "Held on peer"]);
    peer.work(&[
        "update",
        &held.0.to_string(),
        "--after",
        &sibling.0.to_string(),
    ]);
    publish_peer_edit(&peer, include_memories, "Edit held task on peer");
    (local, peer, remote, held, sibling)
}

fn retained_planning_hosts(root: &Path, include_memories: bool) -> PlanningHosts {
    static PEER_EDIT: OnceLock<(test_support::DirSnapshot, engram::WorkId, engram::WorkId)> =
        OnceLock::new();

    // Only callers overlapping the initial preparation share this publication.
    // A later test must create a fresh claim instead of inheriting an aged one.
    let (local, peer, remote, held, sibling) = if include_memories && PEER_EDIT.get().is_none() {
        let (snapshot, held, sibling) = PEER_EDIT.get_or_init(|| {
            let seed = test_support::temp_home().unwrap();
            let (_, _, _, held, sibling) = prepare_peer_edit(seed.path(), true);
            (
                test_support::DirSnapshot::capture(seed.path()),
                held,
                sibling,
            )
        });
        let (local, peer, remote) = restore_hosts(root, snapshot);
        (local, peer, remote, *held, *sibling)
    } else {
        prepare_peer_edit(root, include_memories)
    };

    // Exercise the actual CLI refusal in every independent copy.
    let first = ordinary_sync_output(&local, &[]);
    let error = String::from_utf8_lossy(&first.stderr);
    assert!(
        !first.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(first.stdout, b"");
    assert_eq!(sync_head(&local), remote_tip(&remote));
    assert_eq!(local.title(held), "Held");
    (local, peer, remote, held, sibling)
}

fn assert_retained_planning_preserved_while_advancing(no_push: bool, include_memories: bool) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote, held, sibling) =
        retained_planning_hosts(fixture.path(), include_memories);
    let held_ref = held.0.to_string();
    let held_file = format!(".engram/tasks/{held_ref}.json");
    let peer_task = peer.add_ref("Unrelated peer advance");
    publish_peer_edit(&peer, include_memories, "Advance unrelated task on peer");
    let peer_tip = remote_tip(&remote);
    let held_bytes = sync_file(&local, &held_file);
    assert_eq!(held_bytes, sync_file(&peer, &held_file));

    local.work(&["update", &sibling.0.to_string(), "--title", "Local sibling"]);
    let independent = local.add_ref("Independent task");
    if include_memories {
        local.work(&["remember", "Independent rule", "--key", "independent-rule"]);
    }
    let args: &[&str] = if no_push { &["--no-push"] } else { &[] };
    let output = ordinary_sync_output(&local, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!("Task {held_ref} still held:")),
        "{stderr}"
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let local_tip = sync_head(&local);
    assert_ne!(local_tip, peer_tip);
    let expected_tip = if no_push { &peer_tip } else { &local_tip };
    assert_eq!(remote_tip(&remote), *expected_tip);
    assert_eq!(receipt["pushed"], !no_push);
    assert_eq!(receipt["local_head"], local_tip);
    assert_eq!(receipt["remote_head"], expected_tip.as_str());
    let held_tasks = receipt["held_tasks"].as_array().unwrap();
    assert_eq!(held_tasks.len(), 1, "{receipt}");
    assert_eq!(held_tasks[0]["task"], held_ref);
    assert_eq!(held_tasks[0]["status"], "held");
    assert_eq!(held_tasks[0]["reason"], "active_run");
    assert_eq!(sync_file(&local, &held_file), held_bytes);
    assert_eq!(local.title(held), "Held");
    assert_eq!(local.title(sibling), "Local sibling");
    assert_eq!(title_ref(&local, &peer_task), "Unrelated peer advance");

    if !no_push {
        assert_eq!(run_sync(&peer, &[])["pushed"], false);
        assert_eq!(peer.title(sibling), "Local sibling");
        if include_memories {
            assert_eq!(memory_body(&peer, "independent-rule"), "Independent rule");
        }
    }
    let retry = ordinary_sync_output(&local, args);
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(
        !retry.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(retry.stdout, b"");
    assert_eq!(sync_head(&local), local_tip);
    assert_eq!(remote_tip(&remote), *expected_tip);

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
    assert_eq!(local.title(sibling), "Local sibling");
    assert_eq!(sync_file(&local, &held_file), held_bytes);
    run_sync(&peer, &[]);
    assert_eq!(peer.title(sibling), "Local sibling");
    assert_eq!(title_ref(&peer, &independent), "Independent task");
    if include_memories {
        assert_eq!(memory_body(&peer, "independent-rule"), "Independent rule");
    }
}

#[test]
fn one_command_preserves_retained_planning_while_advancing_with_memories_push() {
    assert_retained_planning_preserved_while_advancing(false, true);
}

#[test]
fn one_command_preserves_retained_planning_while_advancing_with_memories_no_push() {
    assert_retained_planning_preserved_while_advancing(true, true);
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
    assert_eq!(sync_head(&local), tip);
    assert_eq!(local.title(held), "Local  title");
}

#[test]
fn one_command_retries_a_rejected_partial_push_with_the_same_held_bytes() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote, held, sibling) = retained_planning_hosts(root, false);
    let pending = sync_task_file(&local, held);
    let peer_task = peer.add_ref("Peer at first push");
    run_sync(&peer, &["--no-push"]);
    advance_remote_on_first_push(root, &local, &peer, None);
    local.work(&["update", &sibling.0.to_string(), "--title", "Local sibling"]);

    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["pushed"], true);
    assert_eq!(receipt["held_tasks"][0]["task"], held.0.to_string());
    assert_eq!(remote_tip(&remote), sync_head(&local));
    assert_eq!(
        fs::read_to_string(root.join("receive-count"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(sync_task_file(&local, held), pending);
    assert_eq!(local.title(held), "Held");
    assert_eq!(title_ref(&local, &peer_task), "Peer at first push");
}

#[test]
fn one_command_opts_in_then_exchanges_memories_without_a_flag() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path());
    let seed = sync_head(&peer);
    peer.work(&["add", "Peer task before memory opt-in"]);
    assert_eq!(run_sync(&peer, &["--no-push"])["pushed"], false);
    let task_only_tip = sync_head(&peer);
    local.work(&["remember", "First rule", "--key", "rule"]);
    assert_eq!(run_sync(&local, &["--include-memories"])["pushed"], true);
    let enabled_tip = sync_head(&local);
    assert_ne!(enabled_tip, seed);
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let peer_merged = sync_head(&peer);
    let parents = data_worktree::git(
        peer.checkout(),
        &["show", "-s", "--format=%P", &peer_merged],
    );
    let parents = String::from_utf8(parents).unwrap();
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [task_only_tip.as_str(), enabled_tip.as_str()]
    );
    let envelope: Value = serde_json::from_slice(&data_worktree::git(
        peer.checkout(),
        &["show", &format!("{peer_merged}:.engram/project.json")],
    ))
    .unwrap();
    assert_eq!(
        envelope["memory_profile"],
        engram::task_sync::memories::FORMAT
    );
    assert_eq!(memory_body(&peer, "rule"), "First rule");
    assert_eq!(run_sync(&local, &[])["pushed"], false);
    assert_eq!(peer_merged, sync_head(&local));

    local.work(&["remember", "Revised rule", "--key", "rule", "--revise"]);
    let task = local.add_ref("Task with a memory edit");
    assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);
    let local_tip = sync_head(&local);
    assert_eq!(remote_tip(&remote), peer_merged);
    assert_ne!(local_tip, peer_merged);

    peer.work(&["remember", "Peer rule", "--key", "peer-rule"]);
    assert_eq!(run_sync(&peer, &[])["pushed"], true);
    let peer_tip = sync_head(&peer);

    assert_eq!(run_sync(&local, &[])["pushed"], true);
    let local_merged = sync_head(&local);
    let parents = data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%P", &local_merged],
    );
    let parents = String::from_utf8(parents).unwrap();
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [local_tip.as_str(), peer_tip.as_str()]
    );
    assert_eq!(memory_body(&local, "peer-rule"), "Peer rule");
    assert_eq!(run_sync(&peer, &[])["pushed"], false);
    assert_eq!(memory_body(&peer, "rule"), "Revised rule");
    assert_eq!(title_ref(&peer, &task), "Task with a memory edit");
    assert_eq!(sync_head(&peer), local_merged);
    assert_eq!(remote_tip(&remote), local_merged);
}

fn conflict_with_memory_enablement(
    root: &Path,
) -> (
    Host,
    Host,
    std::path::PathBuf,
    engram::WorkId,
    String,
    String,
    std::path::PathBuf,
) {
    let (local, peer, remote) = enrolled_hosts(root);
    let task = sync_task_id(&local, "Shared task");
    let task_ref = task.0.to_string();
    local.work(&["update", &task_ref, "--title", "Local change"]);
    run_sync(&local, &["--no-push"]);
    peer.work(&["update", &task_ref, "--title", "Peer change"]);
    peer.work(&["remember", "Keep the peer's rule", "--key", "peer-rule"]);
    run_sync(&peer, &["--include-memories"]);
    let enabled_tip = sync_head(&peer);
    assert_ne!(
        sync_file(&peer, ".engram/memories/peer-rule/head.json").len(),
        0
    );

    let output = ordinary_sync_output(&local, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("the data merge has conflicts"), "{stderr}");
    let conflict_id = conflict_id_from_stderr(&stderr);
    let conflict_worktree = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict_id);
    assert!(conflict_worktree.is_dir(), "{stderr}");
    (
        local,
        peer,
        remote,
        task,
        enabled_tip,
        conflict_id,
        conflict_worktree,
    )
}

#[test]
fn one_command_reports_the_unmerged_task_stages_and_keeps_the_git_merge() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = enrolled_hosts(fixture.path());
    let task = sync_task_id(&local, "Shared task");
    let task_ref = task.0.to_string();
    let path = format!(".engram/tasks/{task_ref}.json");
    let base = String::from_utf8(sync_file(&local, &path)).unwrap();
    let legacy_head_before = local.head();
    let local_title = "Local  change résumé\u{7f}";
    local.work(&["update", &task_ref, "--title", local_title]);
    peer.git(&["rm", "--", &path]);
    peer.commit("Remove the shared task");
    push(&peer);
    let peer_tip = peer.head();

    let output = ordinary_sync_output(&local, &["--no-push"]);
    let refusal = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{refusal}");
    let conflict_id = conflict_id_from_stderr(&refusal);
    let conflict_wt = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict_id);
    assert!(conflict_wt.is_dir());

    // The attached legacy checkout must remain completely untouched (no MERGE_HEAD).
    assert_eq!(local.head(), legacy_head_before);
    let legacy_git_dir = String::from_utf8(data_worktree::git(
        &local.data(),
        &["rev-parse", "--git-dir"],
    ))
    .unwrap()
    .trim()
    .to_owned();
    assert!(!Path::new(&legacy_git_dir).join("MERGE_HEAD").exists());

    let (_, details) = refusal.split_once("git_task_conflicts=").unwrap();
    assert!(details.contains("Local  change"));
    assert!(!details.contains('\u{7f}'));
    assert!(
        !conflict_wt.join(".git").exists(),
        "isolated conflict directory must be a plain editable directory with no .git link"
    );
    let local_text = String::from_utf8(sync_file(&local, &path)).unwrap();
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

    let local_tip = sync_head(&local);

    // Agent resolves directly as text inside the isolated conflict directory
    // and hands the resolution back through the CLI `--resolve-conflict` flag.
    fs::write(conflict_wt.join(&path), &local_text).unwrap();
    let resolved_output =
        ordinary_sync_output(&local, &["--no-push", "--resolve-conflict", &conflict_id]);
    let resolved_stderr = String::from_utf8_lossy(&resolved_output.stderr);
    assert!(resolved_output.status.success(), "{resolved_stderr}");
    let resolved_receipt: Value = serde_json::from_slice(&resolved_output.stdout).unwrap();
    assert_eq!(resolved_receipt["pushed"], false);
    assert!(resolved_receipt["conflict_notice"].is_string());
    let resolved_tip = sync_head(&local);
    let parents = data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%P", &resolved_tip],
    );
    assert_eq!(
        String::from_utf8(parents)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        [local_tip.as_str(), peer_tip.as_str()]
    );
    assert!(conflict_wt.is_dir());
    assert_eq!(local.title(task), local_title);
}

#[test]
fn one_command_refuses_to_publish_a_merge_that_drops_the_memory_profile() {
    let fixture = test_support::temp_home().unwrap();
    let (local, _, remote, task, enabled_tip, conflict_id, conflict_wt) =
        conflict_with_memory_enablement(fixture.path());
    let local_parent = sync_head(&local);

    // Agent restores local's task and pre-memory project.json (dropping memory_profile)
    // and removes .engram/memories inside the isolated conflict worktree.
    let task_rel = format!(".engram/tasks/{}.json", task.0);
    fs::write(conflict_wt.join(&task_rel), sync_file(&local, &task_rel)).unwrap();
    fs::write(
        conflict_wt.join(".engram/project.json"),
        sync_file(&local, ".engram/project.json"),
    )
    .unwrap();
    let memories_dir = conflict_wt.join(".engram/memories");
    if memories_dir.exists() {
        fs::remove_dir_all(&memories_dir).unwrap();
    }

    let output = ordinary_sync_output(&local, &["--no-push", "--resolve-conflict", &conflict_id]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("drops its memory profile"), "{stderr}");
    assert_eq!(sync_head(&local), local_parent);
    assert_eq!(remote_tip(&remote), enabled_tip);
    assert!(conflict_wt.is_dir());

    // Closing the conflict via the CLI `--abort-conflict --keep-files` succeeds
    // and preserves the edited files on disk without moving the sync ref.
    let abort_output =
        ordinary_sync_output(&local, &["--abort-conflict", &conflict_id, "--keep-files"]);
    let abort_stderr = String::from_utf8_lossy(&abort_output.stderr);
    assert!(abort_output.status.success(), "{abort_stderr}");
    let abort_receipt: Value = serde_json::from_slice(&abort_output.stdout).unwrap();
    assert_eq!(abort_receipt["pushed"], false);
    assert!(abort_receipt["conflict_notice"].is_string());
    assert!(conflict_wt.is_dir());
    assert_eq!(sync_head(&local), local_parent);
}

// Both the conflicting revisions and process-count scenarios start after a
// real memory-enabled push and fast-forward, ahead of the legacy branch.
fn memory_hosts(root: &Path) -> Hosts {
    static WARM: OnceLock<test_support::DirSnapshot> = OnceLock::new();
    let snapshot = WARM.get_or_init(|| {
        let seed = test_support::temp_home().unwrap();
        let (local, peer, _) = enrolled_hosts(seed.path());
        local.work(&["remember", "steady rule v1", "--key", "rule"]);
        local.work(&["remember", "Temporary rule", "--key", "retiring-rule"]);
        local.work(&["add", "Warmup task"]);
        assert_eq!(run_sync(&local, &["--include-memories"])["pushed"], true);
        assert_eq!(run_sync(&peer, &[])["pushed"], false);
        test_support::DirSnapshot::capture(seed.path())
    });
    restore_hosts(root, snapshot)
}

#[test]
fn one_command_stops_on_conflicting_memory_revisions_before_push() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = memory_hosts(fixture.path());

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
    let published = sync_head(&peer);

    let output = ordinary_sync_output(&local, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("the data merge has conflicts"), "{stderr}");
    let conflict_id = conflict_id_from_stderr(&stderr);
    let conflict_wt = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict_id);
    assert!(conflict_wt.is_dir());
    let conflicted_head =
        fs::read_to_string(conflict_wt.join(".engram/memories/rule/head.json")).unwrap();
    assert!(
        conflicted_head.contains("<<<<<<<"),
        "expected conflict markers in memory head.json, got: {conflicted_head}"
    );
    assert_eq!(remote_tip(&remote), published);

    let local_parent = sync_head(&local);
    // Attempting to resolve the memory conflict by replacing local's memory
    // history with the peer's files drops `local_parent`'s revision. Full
    // both-parent memory admission must refuse BEFORE CAS so the sync ref stays
    // on `local_parent` and nothing is pushed.
    let rule_dir = conflict_wt.join(".engram/memories/rule");
    fs::remove_dir_all(&rule_dir).unwrap();
    let peer_rule_files = String::from_utf8(data_worktree::git(
        peer.checkout(),
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &published,
            "--",
            ".engram/memories/rule",
        ],
    ))
    .unwrap();
    for rel in peer_rule_files.lines().filter(|l| !l.is_empty()) {
        let dest = conflict_wt.join(rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(dest, sync_file(&peer, rel)).unwrap();
    }
    fs::write(
        conflict_wt.join(".engram/project.json"),
        sync_file(&local, ".engram/project.json"),
    )
    .unwrap();

    let first_output =
        ordinary_sync_output(&local, &["--no-push", "--resolve-conflict", &conflict_id]);
    let first_stderr = String::from_utf8_lossy(&first_output.stderr);
    assert!(!first_output.status.success(), "{first_stderr}");
    assert!(
        first_stderr.contains("does not preserve the fetched revision history")
            || first_stderr.contains("removes immutable revisions"),
        "{first_stderr}"
    );
    assert_eq!(sync_head(&local), local_parent);
    assert_eq!(remote_tip(&remote), published);
    assert!(conflict_wt.is_dir());
    assert_eq!(memory_body(&local, "rule"), "Local revision");
    assert_eq!(memory_body(&peer, "rule"), "Peer revision");

    // Retrying ordinary sync while the conflict remains open keeps refusing
    // without advancing either ref or mutating memories.
    let retry_output = ordinary_sync_output(&local, &[]);
    let retry_stderr = String::from_utf8_lossy(&retry_output.stderr);
    assert!(!retry_output.status.success(), "{retry_stderr}");
    assert!(
        retry_stderr.contains("isolated sync conflict")
            && retry_stderr.contains("--resolve-conflict"),
        "{retry_stderr}"
    );
    assert_eq!(sync_head(&local), local_parent);
    assert_eq!(remote_tip(&remote), published);
    assert_eq!(memory_body(&local, "rule"), "Local revision");
    assert_eq!(memory_body(&peer, "rule"), "Peer revision");
    let _ = prior_revision;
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
            "commit": sync_head(peer),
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
    let (local, peer, remote) = enrolled_hosts(root);
    let seed = sync_head(&local);
    peer.work(&["add", "Peer task"]);
    peer.work(&["remember", "Peer rule", "--key", "peer-rule"]);
    let prepared = run_sync(&peer, &["--no-push", "--include-memories"]);
    assert_eq!(prepared["pushed"], false);
    assert_eq!(remote_tip(&remote), seed);
    let peer_tip = sync_head(&peer);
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
    let local_head = sync_head(&local);
    let published = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(published).unwrap().trim(), local_head);
    let snapshot = engram::task_sync::git::read_task_snapshot(
        &remote,
        &ProjectId(PROJECT.into()),
        &local_head,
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
    assert_eq!(sync_head(&peer), local_head);
    assert_eq!(peer.title(local_task.id), "Local task");
    assert_eq!(memory_body(&local, "peer-rule"), "Peer rule");
    assert_eq!(memory_body(&peer, "local-rule"), "Local rule");
}

#[test]
fn one_command_refuses_a_different_notes_profile_before_merging() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path());
    let seed = sync_head(&local);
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
    let local_head = sync_head(&local);
    assert_ne!(local_head, seed, "the local export was not committed");
    let parents = data_worktree::git(
        local.checkout(),
        &["show", "-s", "--format=%P", &local_head],
    );
    assert_eq!(String::from_utf8(parents).unwrap().trim(), seed);
    let published = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(published).unwrap().trim(), peer.head());
}

#[test]
fn one_command_preserves_an_ignored_file_when_tips_diverge() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = first_publisher(fixture.path(), &[]);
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
    // Ref-only sync merges divergent tips in memory without touching the legacy
    // checkout, so the ignored local policy file in `.engram-data` stays intact
    // while the merged data commit publishes cleanly.
    let receipt = run_sync(&local, &[]);
    assert_eq!(receipt["pushed"], true);
    assert_eq!(fs::read_to_string(&policy_path).unwrap(), contents);
    assert_eq!(
        sync_file(&local, ".engram/.gitattributes"),
        b"# remote policy\n"
    );
    assert_eq!(remote_tip(&remote), sync_head(&local));
}

#[test]
fn one_command_accepts_a_local_alias_after_a_notes_enabled_import() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = first_publisher(fixture.path(), &NOTES_A);
    let seed = sync_head(&peer);
    assert_eq!(seed, sync_head(&local));

    let output = ordinary_sync_output(&peer, &["--no-push"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("with --origin-machine"), "{stderr}");
    assert_eq!(sync_head(&peer), seed);

    peer.work(&["add", "Peer task"]);
    let prepared = run_sync(&peer, &["--origin-machine", "host-b", "--no-push"]);
    assert_eq!(prepared["pushed"], false);
    assert_ne!(sync_head(&peer), seed);
    let envelope = sync_file(&peer, ".engram/project.json");
    let basis: Value = serde_json::from_slice(&envelope).unwrap();
    assert_eq!(basis["profile"]["origin_machine"], "host-b");

    let first_export = sync_head(&peer);
    let resumed = run_sync(&peer, &["--no-push"]);
    assert_eq!(resumed["pushed"], false);
    assert_eq!(sync_head(&peer), first_export);
}

/// A host enrolled by confirming its own export, or by an import, resumes a
/// sync interrupted after it committed its next export: sync confirms that
/// commit and publishes it. A host whose folder was never imported or
/// confirmed is refused.
#[test]
fn one_command_resumes_a_committed_export_and_refuses_an_unenrolled_host() {
    for imported in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = confirmed_hosts(fixture.path());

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

fn ordinary_sync_git_root_starts(
    host: &Host,
    trace_path: &Path,
    extra: &[&str],
) -> (Value, Vec<Vec<String>>) {
    let trace = engram::task_sync::git::plain_path(trace_path).unwrap();
    let _ = fs::remove_file(&trace);
    let output = command(&host.home, &host.marker)
        .env("GIT_TRACE2_EVENT", &trace)
        .env_remove("GIT_TRACE2_PARENT_SID")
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
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "traced sync {extra:?}: {stderr}");
    let starts: Vec<Vec<String>> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| {
            record["event"] == "start" && !record["sid"].as_str().unwrap().contains('/')
        })
        .map(|record| serde_json::from_value(record["argv"].clone()).unwrap())
        .collect();
    assert!(!starts.is_empty(), "Git trace recorded no process start");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        receipt
            .get("held_tasks")
            .is_none_or(|held| held.as_array().is_some_and(Vec::is_empty)),
        "traced sync {extra:?} had held tasks: {receipt}"
    );
    (receipt, starts)
}

#[test]
fn ordinary_sync_cli_git_process_count_is_bounded_and_independent_of_unrelated_repo_growth() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, _remote) = memory_hosts(root);
    let sync_args = ["--include-memories"];
    let warmup_tip = sync_head(&local);
    assert_ne!(local.head(), warmup_tip);
    assert_ne!(peer.head(), warmup_tip);
    assert_eq!(sync_head(&peer), warmup_tip);
    assert_eq!(
        peer.title(sync_task_id(&peer, "Warmup task")),
        "Warmup task"
    );
    assert_eq!(memory_body(&peer, "rule"), "steady rule v1");

    for host in [&local, &peer] {
        let code = host.checkout();
        let mut gitignore = fs::read_to_string(code.join(".gitignore")).unwrap();
        gitignore.push_str("!/unrelated/\n!/unrelated/**\n");
        fs::write(code.join(".gitignore"), gitignore).unwrap();
        data_worktree::git(code, &["add", "--", ".gitignore"]);
        data_worktree::git(
            code,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "Allow unrelated code files",
            ],
        );
    }

    let grow_unrelated = |host: &Host, commits: usize, files_per_commit: usize| {
        let code = host.checkout();
        let dir = code.join("unrelated");
        fs::create_dir_all(&dir).unwrap();
        for c in 0..commits {
            for i in 0..files_per_commit {
                let idx = c * files_per_commit + i;
                let kind = if idx.is_multiple_of(2) {
                    "tracked"
                } else {
                    "untracked"
                };
                fs::write(dir.join(format!("{kind}-{idx}.rs")), "// untouched\n").unwrap();
            }
            data_worktree::git(code, &["add", "--", "unrelated/tracked-*.rs"]);
            data_worktree::git(
                code,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-m",
                    &format!("Unrelated code commit {c}"),
                ],
            );
        }
    };

    // Compare the same task and memory change from the same data history.
    // Only the code history grows. The two arms have separate Git remotes,
    // stores and trace files, so neither needs to wait on the other's pushes.
    let grown = test_support::temp_home().unwrap();
    let (grown_local, grown_peer, _) =
        restore_hosts(grown.path(), &test_support::DirSnapshot::capture(root));
    let measure = |root: &Path, local: &Host, peer: &Host| {
        assert_eq!(sync_head(local), warmup_tip);
        let (noop, noop_starts) =
            ordinary_sync_git_root_starts(peer, &root.join("sync-noop.trace.json"), &sync_args);
        assert_eq!(noop["pushed"], false);
        assert_eq!(sync_head(peer), warmup_tip);

        local.work(&["add", "Tracked push"]);
        local.work(&["remember", "steady rule v2", "--key", "rule", "--revise"]);
        let (push, push_starts) =
            ordinary_sync_git_root_starts(local, &root.join("sync-push.trace.json"), &sync_args);
        assert_eq!(push["pushed"], true);
        let pushed_tip = sync_head(local);
        assert_ne!(pushed_tip, warmup_tip);

        let (ff, ff_starts) =
            ordinary_sync_git_root_starts(peer, &root.join("sync-ff.trace.json"), &sync_args);
        assert_eq!(ff["pushed"], false);
        assert_eq!(sync_head(peer), pushed_tip);
        assert_eq!(
            peer.title(sync_task_id(peer, "Tracked push")),
            "Tracked push"
        );
        assert_eq!(memory_body(peer, "rule"), "steady rule v2");
        (noop_starts, push_starts, ff_starts)
    };

    let ((noop_before, push_before, ff_before), (noop_after, push_after, ff_after)) =
        std::thread::scope(|scope| {
            let before = scope.spawn(|| measure(root, &local, &peer));
            // Grow both code checkouts by 120 tracked/untracked files over three commits.
            grow_unrelated(&grown_local, 3, 40);
            grow_unrelated(&grown_peer, 3, 40);
            let after = measure(grown.path(), &grown_local, &grown_peer);
            (before.join().unwrap(), after)
        });

    assert_eq!(
        noop_after.len(),
        noop_before.len(),
        "ordinary sync no-op Git starts grew with unrelated repo size: before={noop_before:?} after={noop_after:?}"
    );
    assert_eq!(
        push_after.len(),
        push_before.len(),
        "ordinary sync local-edit push Git starts grew with unrelated repo size: before={push_before:?} after={push_after:?}"
    );
    assert_eq!(
        ff_after.len(),
        ff_before.len(),
        "ordinary sync fast-forward Git starts grew with unrelated repo size: before={ff_before:?} after={ff_after:?}"
    );

    let files_refs = !local.checkout().join(".git/reftable").exists();
    let (max_noop, max_push, max_ff) = if files_refs {
        (60, 105, 120)
    } else {
        (66, 115, 130)
    };
    assert!(
        noop_before.len() <= max_noop,
        "ordinary sync no-op Git starts regressed: {} > {max_noop}: {noop_before:?}",
        noop_before.len()
    );
    assert!(
        push_before.len() <= max_push,
        "ordinary sync local-edit push Git starts regressed: {} > {max_push}: {push_before:?}",
        push_before.len()
    );
    assert!(
        ff_before.len() <= max_ff,
        "ordinary sync fast-forward Git starts regressed: {} > {max_ff}: {ff_before:?}",
        ff_before.len()
    );
}

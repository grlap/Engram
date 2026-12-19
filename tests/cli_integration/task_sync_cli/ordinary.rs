use super::*;
use std::sync::OnceLock;
#[path = "completion_choice.rs"]
mod completion_choice;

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
    let mut require_full_apply = false;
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
            "--require-full-apply" => {
                require_full_apply = true;
                index += 1;
            }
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
                    require_full_apply,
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
        assert!(
            receipt.withheld_tasks.is_empty(),
            "in-process sync {extra:?} had withheld tasks: {:?}",
            receipt.withheld_tasks
        );
        assert!(
            !receipt.publication_status.as_ref().is_some_and(|status| {
                status.application == engram::work_service::SyncApplication::Partial
            }),
            "in-process sync {extra:?} applied partially: {:?}",
            receipt.publication_status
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
    sync_cli(host, &["task-sync", "sync"], extra)
}

fn plain_sync(host: &Host, extra: &[&str]) -> Output {
    command(&host.home, &host.marker)
        .args([
            "sync",
            "--actor-id",
            "operator",
            "--session-id",
            "sync-operator",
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

fn sync_cli(host: &Host, command_path: &[&str], extra: &[&str]) -> Output {
    command(&host.home, &host.marker)
        .args(command_path)
        .args([
            "--actor-id",
            "operator",
            "--session-id",
            "sync-operator",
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

fn complete(host: &Host, task: &str, summary: &str) {
    host.work(&["claim", task]);
    host.verbs()
        .done(
            engram::DoneInput {
                work_ref: Some(task.into()),
                summary: Some(summary.into()),
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
}

fn seal_ids(host: &Host, task: engram::WorkId) -> Vec<String> {
    let database = project_database_path(&host.home, &ProjectId(PROJECT.into()));
    let db = rusqlite::Connection::open(database).unwrap();
    db.prepare("SELECT seal_id FROM work_completion_seals WHERE work_id=?1")
        .unwrap()
        .query_map([task.0.to_string()], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn one_command_reconciles_sealed_child_and_incoming_siblings_before_and_after_checkout_ff() {
    let seed = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(seed.path());
    let root = local.add_ref("Parent");
    let child_ref = local.add_ref_under("Required child", Some(&root));
    let other_ref = local.add_ref("Independent");
    publish_seed(&local, &peer, true);
    let [parent, child, other] = sync_task_ids(&local, ["Parent", "Required child", "Independent"]);
    complete(&local, &child_ref, "Completed locally");
    let seals = seal_ids(&local, child);
    assert_eq!(seals.len(), 1);
    let private = local.add_ref("Local addition");
    local.work(&["remember", "First", "--key", "local-rule"]);
    local.work(&["remember", "Second", "--key", "local-rule", "--revise"]);

    let first = peer.add_ref_under("First sibling", Some(&root));
    let second = peer.add_ref_under("Second sibling", Some(&root));
    peer.work(&["update", &second, "--after", &first]);
    complete(&peer, &other_ref, "Completed on peer");
    publish_peer_edit(
        &peer,
        true,
        "Add siblings and report independent completion",
    );
    assert_eq!(peer.task_file(child), local.task_file(child));
    let [first, second] = sync_task_ids(&peer, ["First sibling", "Second sibling"]);
    let snapshot = test_support::DirSnapshot::capture(seed.path());

    for advanced in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = restore_hosts(fixture.path(), &snapshot);
        if advanced {
            local.merge_from(&peer);
            assert_eq!(local.head(), peer.head());
        }
        let attached = local.head();
        let output = sync_cli(&local, &["sync"], &["--no-push"]);
        assert!(
            output.status.success(),
            "advanced={advanced}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["pushed"], false);
        assert_eq!(receipt["remote_head"], remote_tip(&remote));
        assert_eq!(local.head(), attached);
        let database = project_database_path(&local.home, &ProjectId(PROJECT.into()));
        let store = SqliteStore::open(&database).unwrap();
        for id in [child, first, second] {
            let item = store.get_work_item(id).unwrap();
            assert_eq!(item.parent_id, Some(parent));
            assert_eq!(item.child_requirement, engram::ChildRequirement::Required);
        }
        let required = store.work_prerequisites(second).unwrap();
        assert_eq!(required.len(), 1);
        assert_eq!(required[0].work_id, first);
        assert_eq!(
            store.get_work_item(child).unwrap().lifecycle,
            engram::WorkLifecycle::Completed
        );
        let reported = store.get_work_item(other).unwrap();
        assert_eq!(reported.lifecycle, engram::WorkLifecycle::Completed);
        assert!(reported.restored && reported.active_run_id.is_none());
        drop(store);
        assert_eq!(seal_ids(&local, child), seals);
        assert_eq!(seal_ids(&local, other), Vec::<String>::new());
        assert_eq!(title_ref(&local, &private), "Local addition");
        assert_eq!(memory_body(&local, "local-rule"), "Second");
        assert_eq!(
            sync_task_file(&local, child)["completion"]["summary"],
            "Completed locally"
        );
        let before = feed_rows(&database, true);
        let retry = run_sync(&local, &[]);
        assert_eq!(retry["local_head"], receipt["local_head"]);
        assert_eq!(feed_rows(&database, true), before);
        assert_eq!(seal_ids(&local, child), seals);
        if advanced {
            run_sync(&peer, &[]);
            assert_eq!(title_ref(&peer, &private), "Local addition");
            assert_eq!(memory_body(&peer, "local-rule"), "Second");
            assert_eq!(memory_revision(&peer, "local-rule", Some(1)), "First");
            assert_eq!(seal_ids(&peer, child), Vec::<String>::new());
        }
    }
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
    memory_revision(host, key, None)
}

fn memory_revision(host: &Host, key: &str, revision: Option<u64>) -> String {
    let receipt = host
        .verbs()
        .memories(
            &engram::verbs::MemoriesInput {
                query: Some(key.into()),
                revision,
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

pub(super) fn remote_tip(remote: &Path) -> String {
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

fn claim_for_sync(host: &Host, work_ref: &str) {
    // Use a long claim TTL in snapshot seeds so materialized copies keep a live
    // claim across the whole test run without adding any clock check.
    host.verbs()
        .claim(
            engram::verbs::ClaimInput {
                work_ref: work_ref.into(),
                ttl_seconds: Some(36_000),
                recover: None,
            },
            chrono::Utc::now(),
        )
        .unwrap();
}

fn prepare_peer_edit(root: &Path, include_memories: bool) -> PlanningHosts {
    let (local, peer, remote) = new_hosts(root);
    let parent = local.add_ref("Shared task");
    let held_ref = local.add_ref_under("Held", Some(&parent));
    local.work(&["add", "Sibling", "--under", &parent]);
    // Publish the claim activity with the children. Both hosts must start
    // from the same commit so the peer's edit can fast-forward locally.
    claim_for_sync(&local, &held_ref);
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
    peer.add_ref("Admitted beside the hold");
    publish_peer_edit(&peer, include_memories, "Edit held task on peer");
    (local, peer, remote, held, sibling)
}

fn retained_planning_hosts(root: &Path, include_memories: bool) -> PlanningHosts {
    static PLAIN_HELD: OnceLock<(test_support::DirSnapshot, engram::WorkId, engram::WorkId)> =
        OnceLock::new();
    static MEMORIES_HELD: OnceLock<(test_support::DirSnapshot, engram::WorkId, engram::WorkId)> =
        OnceLock::new();

    // Build and exercise the initial CLI hold refusal once per memory profile,
    // then materialize independent stores, Git repos and bare remotes per caller.
    let cache = if include_memories {
        &MEMORIES_HELD
    } else {
        &PLAIN_HELD
    };
    let (snapshot, held, sibling) = cache.get_or_init(|| {
        let seed = test_support::temp_home().unwrap();
        let (local, peer, remote, held, sibling) = prepare_peer_edit(seed.path(), include_memories);
        let first = ordinary_sync_output(&local, &[]);
        let error = String::from_utf8_lossy(&first.stderr);
        assert!(
            !first.status.success() && error.contains("active_run"),
            "{error}"
        );
        assert!(
            error.contains(&sync_head(&local)) && !error.contains("--resolve-conflict"),
            "{error}"
        );
        let admitted = sync_task_id(&peer, "Admitted beside the hold");
        assert!(error.contains(&format!("task {}", admitted.0)), "{error}");
        assert_eq!(local.title(admitted), "Admitted beside the hold");
        assert_eq!(first.stdout, b"");
        assert_eq!(sync_head(&local), remote_tip(&remote));
        assert_eq!(local.title(held), "Held");
        (
            test_support::DirSnapshot::capture(seed.path()),
            held,
            sibling,
        )
    });
    let (local, peer, remote) = restore_hosts(root, snapshot);
    (local, peer, remote, *held, *sibling)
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
fn ordinary_divergent_merge_defers_active_run_and_delivers_independent_correction() {
    use engram::{HostControlRequest, HostControlServer, NamedRootBindingKind};

    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let acceptance = local.add_ref("Acceptance");
    let prerequisite = local.add_ref("Existing prerequisite");
    local.work(&["claim", &acceptance]);
    local.work(&["note", &acceptance, "Checks finished, awaiting correction"]);
    let project = ProjectId(PROJECT.into());
    let database = project_database_path(&local.home, &project);
    let store = SqliteStore::open(&database).unwrap();
    let task = store
        .resolve_work_ref(&project, &acceptance)
        .unwrap()
        .work_id;
    let claim = store.current_work_claim(task).unwrap().unwrap();
    let mut host = HostControlServer::open(
        &database,
        project.clone(),
        "author".into(),
        claim.holder.clone(),
        None,
    )
    .unwrap();
    host.handle(HostControlRequest::NamedRootBind {
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
        workspace_id: "acceptance-workspace".into(),
        generation: 1,
        named_at: chrono::Utc::now(),
        kind: NamedRootBindingKind::Bound,
        end_reason: None,
        idempotency_key: "acceptance-root".into(),
    })
    .unwrap();
    let mut root = || {
        host.handle(HostControlRequest::NamedRootRead {
            run_id: claim.run_id,
            claim_id: claim.claim_id,
        })
        .unwrap()
    };
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    peer.work(&["update", &acceptance, "--title", "Incoming acceptance"]);
    peer.work(&["update", &acceptance, "--after", &prerequisite]);
    let prerequisite_id = sync_task_id(&local, "Existing prerequisite");
    let incoming = run_sync(&peer, &[])["local_head"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!(".engram/tasks/{}.json", task.0);
    let peer_bytes = sync_file(&peer, &path);

    // Acceptance waits for delivery, but the correction has no graph edge to it.
    let correction = local.add_ref("Independent correction");
    let correction_id = store
        .resolve_work_ref(&project, &correction)
        .unwrap()
        .work_id;
    let before = store.get_work_item(task).unwrap();
    assert_eq!(before.active_run_id, Some(claim.run_id));
    let binding = root();
    let evidence = store.work_run_evidence(claim.run_id).unwrap();
    assert_eq!(evidence.len(), 1);
    let output = sync_cli(&local, &["sync"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["held_tasks"][0]["task"], task.0.to_string());
    assert_eq!(receipt["held_tasks"][0]["reason"], "active_run");
    assert!(
        stderr.contains(&task.0.to_string()) && stderr.contains("active_run"),
        "{stderr}"
    );
    let merged = remote_tip(&remote);
    assert_eq!(receipt["pushed"], true);
    assert_eq!(receipt["local_head"], merged);
    assert_eq!(receipt["remote_head"], merged);
    assert_eq!(sync_file(&local, &path), peer_bytes);
    local.git(&["merge-base", "--is-ancestor", &incoming, &merged]);
    let first_parent = format!("{merged}^1");
    let local_export = data_worktree::git(
        local.checkout(),
        &[
            "show",
            &format!("{first_parent}:.engram/tasks/{}.json", correction_id.0),
        ],
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&local_export).unwrap()["id"],
        correction_id.0.to_string()
    );
    assert_eq!(
        sync_file(&local, &format!(".engram/tasks/{}.json", correction_id.0)),
        local_export
    );
    assert_eq!(run_sync(&peer, &[])["pushed"], false);
    assert_eq!(peer.title(correction_id), "Independent correction");
    assert_eq!(sync_file(&peer, &path), peer_bytes);
    assert_eq!(store.get_work_item(task).unwrap(), before);
    assert_eq!(store.current_work_claim(task).unwrap(), Some(claim.clone()));
    assert_eq!(store.work_run_evidence(claim.run_id).unwrap(), evidence);
    assert_eq!(root(), binding);
    let pending = || {
        store
            .task_sync_folder_head(
                &project,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
            )
            .unwrap()
            .unwrap()
            .1
            .pending
    };
    assert!(pending().contains_key(&task));
    let held_retry = ordinary_sync_output(&local, &[]);
    assert!(
        String::from_utf8_lossy(&held_retry.stderr).contains("active_run"),
        "{held_retry:?}"
    );
    assert_eq!(sync_head(&local), merged);
    assert_eq!(remote_tip(&remote), merged);
    assert_eq!(store.current_work_claim(task).unwrap(), Some(claim));

    local.work(&[
        "update",
        &acceptance,
        "--release",
        "--reason",
        "Correction received",
    ]);
    let retry = run_sync(&local, &[]);
    assert!(retry.get("held_tasks").is_none(), "{retry}");
    assert_eq!(local.title(task), "Incoming acceptance");
    let applied = store.work_prerequisites(task).unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].work_id, prerequisite_id);
    assert!(pending().is_empty());
    assert_eq!(retry["pushed"], false);
    assert_eq!(retry["local_head"], merged);
    assert_eq!(retry["remote_head"], merged);
    assert_eq!(remote_tip(&remote), merged);
    for side in [&peer, &local] {
        assert_eq!(run_sync(side, &[])["local_head"], merged);
    }
    assert_eq!(remote_tip(&remote), merged);
}

#[test]
fn ordinary_divergent_merge_keeps_barriers_for_linked_changes_local_edits_and_no_push() {
    let seed = test_support::temp_home().unwrap();
    let (seed_local, seed_peer, seed_remote) = new_hosts(seed.path());
    let active = seed_local.add_ref("Local acceptance");
    let prerequisite = seed_local.add_ref("Existing prerequisite");
    claim_for_sync(&seed_local, &active);
    publish_seed(&seed_local, &seed_peer, false);
    for side in [&seed_local, &seed_peer] {
        start_at_confirmed_head(side);
    }
    let task = sync_task_id(&seed_local, "Local acceptance");
    seed_peer.work(&["update", &active, "--title", "Private peer title"]);
    seed_peer.work(&["update", &active, "--after", &prerequisite]);
    run_sync(&seed_peer, &[]);
    let incoming = remote_tip(&seed_remote);
    let correction = seed_local.add_ref("Local correction");
    let snapshot = test_support::DirSnapshot::capture(seed.path());

    for (linked, no_push) in [(true, false), (false, false), (false, true)] {
        let fixture = test_support::temp_home().unwrap();
        let (local, _peer, remote) = restore_hosts(fixture.path(), &snapshot);
        if linked {
            local.work(&["update", &correction, "--after", &active]);
        } else if !no_push {
            // Git can merge this with the title, but the result would
            // publish a local edit of the very task being held.
            local.work(&["update", &active, "--priority", "3"]);
        }
        let args: &[&str] = if no_push { &["--no-push"] } else { &[] };
        let output = ordinary_sync_output(&local, args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            error.contains("active_run") && error.contains(&task.0.to_string()),
            "{error}"
        );
        assert!(!error.contains("Private peer title"), "{error}");
        assert_eq!(remote_tip(&remote), incoming);
        assert_eq!(local.title(task), "Local acceptance");
        assert_eq!(sync_task_file(&local, task)["title"], "Local acceptance");
        let other = sync_task_id(&local, "Local correction");
        if linked {
            assert!(
                error.contains("prerequisite") && error.contains(&other.0.to_string()),
                "{error}"
            );
        } else if !no_push {
            assert_eq!(sync_task_file(&local, task)["priority"], 3);
        }
    }
}

fn add_child(local: &Host, parent: &str, title: &str, optional: bool) -> String {
    let child = local
        .verbs()
        .add(
            engram::verbs::AddInput {
                title: title.into(),
                under: Some(parent.into()),
                optional,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    child.value["work"]["short_ref"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn ordinary_divergent_merge_follows_required_children_but_allows_optional_siblings() {
    for (optional, through_child) in [(false, false), (false, true), (true, false)] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = new_hosts(fixture.path());
        let parent = local.add_ref("Parent");
        let child = add_child(&local, &parent, "Child", optional);
        let active = if through_child {
            let task = local.add_ref("Acceptance");
            local.work(&["update", &child, "--after", &task]);
            task
        } else {
            child
        };
        let other = if optional {
            add_child(&local, &parent, "Correction", true)
        } else {
            local.add_ref("Correction")
        };
        let prerequisite = local.add_ref("Prerequisite");
        local.work(&["claim", &active]);
        publish_seed(&local, &peer, false);
        for side in [&local, &peer] {
            start_at_confirmed_head(side);
        }
        let [held, outgoing, bridge] = sync_task_ids(
            &local,
            [
                if through_child { "Acceptance" } else { "Child" },
                "Correction",
                if through_child { "Child" } else { "Parent" },
            ],
        );
        peer.work(&["update", &active, "--after", &prerequisite]);
        if optional {
            local.work(&["update", &other, "--title", "Updated correction"]);
        } else {
            local.work(&["update", &other, "--after", &parent]);
        }
        run_sync(&peer, &[]);
        let incoming = remote_tip(&remote);
        let output = ordinary_sync_output(&local, &[]);
        if optional {
            assert_eq!(output.status.code(), Some(3), "{output:?}");
            let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(receipt["pushed"], true);
            assert_eq!(receipt["held_tasks"][0]["task"], held.0.to_string());
            assert_ne!(remote_tip(&remote), incoming);
        } else {
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let message = String::from_utf8_lossy(&output.stderr);
            for expected in [
                "active_run",
                if through_child {
                    "prerequisite"
                } else {
                    "required child"
                },
                &held.0.to_string(),
                &outgoing.0.to_string(),
                &bridge.0.to_string(),
            ] {
                assert!(message.contains(expected), "{message}");
            }
            assert_eq!(remote_tip(&remote), incoming);
        }
    }
}

#[test]
fn ordinary_divergent_merge_names_both_tasks_when_the_active_parent_holds_a_child_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let parent = local.add_ref("Parent");
    let child = add_child(&local, &parent, "Optional child", true);
    let prerequisite = local.add_ref("Prerequisite");
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    let [parent_id, child_id] = sync_task_ids(&local, ["Parent", "Optional child"]);
    local.work(&["update", &child, "--title", "Private local title"]);
    local.work(&["claim", &parent]);
    peer.work(&["update", &parent, "--title", "Private peer title"]);
    peer.work(&["update", &parent, "--priority", "3"]);
    peer.work(&["update", &child, "--after", &prerequisite]);
    run_sync(&peer, &[]);
    let incoming = remote_tip(&remote);

    // The child's title merges cleanly with the incoming prerequisite,
    // but admission holds the relation change under the active parent.
    let directory = fixture.path().join("comparisons");
    for args in [&[][..], &["--comparison-dir", directory.to_str().unwrap()]] {
        let output = ordinary_sync_output(&local, args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let message = String::from_utf8(output.stderr).unwrap();
        for expected in [
            "active_run",
            "parent link",
            &parent_id.0.to_string(),
            &child_id.0.to_string(),
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(
            !message.contains("Private local title") && !message.contains("Private peer title")
        );
        assert_eq!(remote_tip(&remote), incoming);
        assert_eq!(sync_task_file(&local, parent_id)["title"], "Parent");
        assert_eq!(
            sync_task_file(&local, child_id)["prerequisites"],
            serde_json::json!([])
        );
    }
}

#[test]
fn ordinary_divergent_merge_keeps_parent_completion_blocked_by_a_live_child() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let parent = local.add_ref("Parent");
    let child = add_child(&local, &parent, "Optional child", true);
    local.work(&["claim", &child]);
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    let [parent_id, child_id] = sync_task_ids(&local, ["Parent", "Optional child"]);
    let store = SqliteStore::open(project_database_path(
        &local.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    let claim = store.current_work_claim(child_id).unwrap().unwrap();
    let before = sync_task_file(&local, parent_id);
    complete(&peer, &parent, "Peer completion");
    publish_peer_edit(&peer, false, "Complete parent");
    let incoming = remote_tip(&remote);
    local.add_ref("Independent correction");

    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("active_run") && error.contains(&parent_id.0.to_string()),
        "{error}"
    );
    assert_eq!(remote_tip(&remote), incoming);
    assert_eq!(sync_task_file(&local, parent_id), before);
    assert_eq!(
        store.get_work_item(parent_id).unwrap().lifecycle,
        engram::WorkLifecycle::Open
    );
    assert_eq!(store.current_work_claim(child_id).unwrap(), Some(claim));
}

#[test]
fn ordinary_divergent_merge_names_the_overlapping_task_among_multiple_holds() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let first = local.add_ref("First acceptance");
    let second = local.add_ref("Second acceptance");
    let prerequisite = local.add_ref("Prerequisite");
    local.work(&["claim", &first]);
    local.work(&["claim", &second]);
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    let mut ids = sync_task_ids(&local, ["First acceptance", "Second acceptance"]);
    ids.sort();
    let [separable, overlap] = ids.map(|id| id.0.to_string());
    for id in [&separable, &overlap] {
        peer.work(&["update", id, "--after", &prerequisite]);
    }
    run_sync(&peer, &[]);
    let incoming = remote_tip(&remote);
    local.work(&["update", &overlap, "--priority", "3"]);
    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    for expected in ["active_run", "overlap", &overlap] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!message.contains(&separable), "{message}");
    assert_eq!(remote_tip(&remote), incoming);
    assert_eq!(sync_task_file(&local, ids[1])["priority"], 3);
}

#[test]
fn ordinary_divergent_merge_blocks_removed_and_incoming_prerequisite_links() {
    for removing in [true, false] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = new_hosts(fixture.path());
        let active = local.add_ref("Acceptance");
        let other = local.add_ref("Correction");
        let prerequisite = local.add_ref("Existing prerequisite");
        if removing {
            local.work(&["update", &other, "--after", &active]);
        } else {
            // Neither side changes this intermediate task during the merge.
            local.work(&["update", &prerequisite, "--after", &other]);
        }
        local.work(&["claim", &active]);
        publish_seed(&local, &peer, false);
        for side in [&local, &peer] {
            start_at_confirmed_head(side);
        }
        let [held, outgoing, intermediate] = sync_task_ids(
            &local,
            ["Acceptance", "Correction", "Existing prerequisite"],
        );
        peer.work(&["update", &active, "--after", &prerequisite]);
        if removing {
            local.work(&["update", &other, "--drop-after", &active]);
        } else {
            local.work(&["update", &other, "--title", "Updated correction"]);
        }
        run_sync(&peer, &[]);
        let incoming = remote_tip(&remote);
        let output = ordinary_sync_output(&local, &[]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let message = String::from_utf8(output.stderr).unwrap();
        for expected in [
            "active_run",
            "prerequisite",
            &held.0.to_string(),
            &outgoing.0.to_string(),
        ] {
            assert!(message.contains(expected), "{message}");
        }
        if !removing {
            assert!(message.contains(&intermediate.0.to_string()), "{message}");
        }
        assert_eq!(remote_tip(&remote), incoming);
        assert_eq!(
            sync_task_file(&local, held)["prerequisites"],
            serde_json::json!([])
        );
    }
}

#[test]
fn ordinary_divergent_merge_reports_the_hold_when_a_retry_opens_a_conflict() {
    rejected_deferral_retry(false);
}

#[test]
fn ordinary_divergent_merge_distinguishes_a_rejected_push_from_a_blocked_retry() {
    rejected_deferral_retry(true);
}

fn rejected_deferral_retry(link_on_retry: bool) {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote) = new_hosts(root);
    let active = local.add_ref("Acceptance");
    let correction = local.add_ref("Correction");
    let prerequisite = local.add_ref("Existing prerequisite");
    local.work(&["claim", &active]);
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    let [held, competing] = sync_task_ids(&local, ["Acceptance", "Correction"]);
    peer.work(&["update", &active, "--after", &prerequisite]);
    run_sync(&peer, &[]);
    // The first fetch sees only the held edit. The first push races a
    // second peer edit that either links or conflicts with the correction.
    if link_on_retry {
        peer.work(&["update", &prerequisite, "--after", &correction]);
    } else {
        peer.work(&["update", &correction, "--title", "Peer correction"]);
    }
    run_sync(&peer, &["--no-push"]);
    advance_remote_on_first_push(root, &local, &peer, None);
    local.work(&["update", &correction, "--title", "Local correction"]);
    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert_eq!(remote_tip(&remote), sync_head(&peer));
    assert_eq!(
        fs::read_to_string(root.join("receive-count"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    if link_on_retry {
        let blocked = sync_head(&local);
        let first_parent =
            data_worktree::git(local.checkout(), &["rev-parse", &format!("{blocked}^1")]);
        let attempted = std::str::from_utf8(&first_parent).unwrap().trim();
        for expected in [
            "prerequisite",
            &format!("local import at {attempted}"),
            &format!("attempted_commit={attempted} publication=rejected"),
            &format!("candidate_commit={blocked} publication=blocked"),
            &format!("held_task={} reason=active_run", held.0),
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert_eq!(message.matches("attempted_commit=").count(), 1, "{message}");
        return;
    }
    let (status, details) = message
        .split_once("git_task_conflicts=")
        .unwrap_or_else(|| panic!("{message}"));
    for expected in [
        "publication=rejected",
        "reason=active_run",
        &held.0.to_string(),
        "--resolve-conflict",
    ] {
        assert!(status.contains(expected), "{status}");
    }
    assert_eq!(status.matches("conflict_id=").count(), 1);
    let rows: Vec<Value> = serde_json::from_str(details).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["task"], competing.0.to_string());
}

#[test]
fn ordinary_divergent_merge_reports_committed_hold_on_rejected_push() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let active = local.add_ref("Acceptance");
    let prerequisite = local.add_ref("Existing prerequisite");
    local.work(&["claim", &active]);
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    let task = sync_task_id(&local, "Acceptance");
    peer.work(&["update", &active, "--after", &prerequisite]);
    run_sync(&peer, &[]);
    let incoming = remote_tip(&remote);
    local.add_ref("Independent correction");
    data_worktree::git(
        &remote,
        &["config", "receive.hideRefs", "refs/heads/engram-data"],
    );
    let output = ordinary_sync_output(&local, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    for expected in [
        "publication=rejected",
        "reason=active_run",
        &task.0.to_string(),
    ] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!message.contains("hidden ref"), "{message}");
    assert_ne!(sync_head(&local), incoming);
    assert_eq!(remote_tip(&remote), incoming);
    let retry = ordinary_sync_output(&local, &[]);
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("active_run"),
        "{retry:?}"
    );
    assert_eq!(remote_tip(&remote), incoming);
}

#[test]
fn ordinary_divergent_merge_keeps_competing_active_titles_in_one_editable_conflict() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let active = local.add_ref("Acceptance");
    local.work(&["claim", &active]);
    publish_seed(&local, &peer, false);
    for side in [&local, &peer] {
        start_at_confirmed_head(side);
    }
    let task = sync_task_id(&local, "Acceptance");
    let db = SqliteStore::open(project_database_path(
        &local.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    peer.work(&["update", &active, "--title", "Peer choice"]);
    run_sync(&peer, &[]);
    let incoming = remote_tip(&remote);
    local.work(&["update", &active, "--title", "Local choice"]);
    local.add_ref("Independent correction");
    let claim = db.current_work_claim(task).unwrap().unwrap();
    let open = || {
        let output = ordinary_sync_output(&local, &[]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("--resolve-conflict"), "{error}");
        let (_, json) = error.split_once("git_task_conflicts=").unwrap();
        let rows: Vec<Value> = serde_json::from_str(json).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["task"], task.0.to_string());
        conflict_id_from_stderr(&error)
    };
    let conflict = open();
    assert_eq!(open(), conflict);
    assert_eq!(remote_tip(&remote), incoming);
    assert_eq!(local.title(task), "Local choice");
    assert_eq!(db.current_work_claim(task).unwrap(), Some(claim));
}

#[test]
fn one_command_retries_released_hold_beside_unchanged_local_child() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(fixture.path());
    let held = local.add_ref("Held");
    let parent = local.add_ref("Parent");
    let child = local.add_ref_under("Required child", Some(&parent));
    local.work(&["claim", &held]);
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    let [held_id, child_id] = sync_task_ids(&local, ["Held", "Required child"]);
    peer.work(&["update", &held, "--title", "Peer edit"]);
    peer.work(&["update", &held, "--priority", "0"]);
    publish_peer_edit(&peer, false, "Edit held task");
    let blocked = ordinary_sync_output(&local, &["--no-push"]);
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(sync_head(&local), peer.head());
    local.work(&["update", &held, "--release", "--reason", "Ready for import"]);
    complete(&local, &child, "Completed during hold");
    let seals = seal_ids(&local, child_id);
    let private = local.add_ref_under("Local sibling", Some(&parent));
    let sibling = peer.add_ref_under("New sibling", Some(&parent));
    publish_peer_edit(&peer, false, "Add sibling beside unchanged child");
    local.merge_from(&peer);

    let retry = sync_cli(&local, &["sync"], &["--no-push"]);
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(local.title(held_id), "Peer edit");
    assert_eq!(title_ref(&local, &sibling), "New sibling");
    assert_eq!(title_ref(&local, &private), "Local sibling");
    let [parent_id, private_id] = sync_task_ids(&local, ["Parent", "Local sibling"]);
    assert_eq!(
        sync_task_file(&local, private_id)["parent_id"],
        parent_id.0.to_string()
    );
    assert_eq!(seal_ids(&local, child_id), seals);
    assert_eq!(
        sync_task_file(&local, child_id)["completion"]["summary"],
        "Completed during hold"
    );
}

struct RestoredDependencySeed {
    snapshot: test_support::DirSnapshot,
    second: String,
    held_id: engram::WorkId,
    first_id: engram::WorkId,
    second_id: engram::WorkId,
}

#[test]
fn one_command_exports_new_dependents_after_the_peer_restores_a_held_task() {
    let seed_dir = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(seed_dir.path());
    let held = local.add_ref("Held");
    let first = local.add_ref("First");
    let second = local.add_ref("Second");
    local.work(&["update", &first, "--after", &second]);
    claim_for_sync(&local, &held);
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    let [held_id, first_id, second_id] = sync_task_ids(&local, ["Held", "First", "Second"]);
    let path = format!(".engram/tasks/{}.json", held_id.0);
    peer.git(&["rm", "--", &path]);
    peer.commit("Remove held task");
    push(&peer);
    let blocked = sync_cli(&local, &["sync"], &["--no-push"]);
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(sync_head(&local), peer.head());
    local.work(&["update", &held, "--release", "--reason", "Ready for import"]);
    // The two versions are valid separately. Exporting the new Second
    // alone would leave First and Second waiting on each other.
    local.work(&["update", &first, "--drop-after", &second]);
    local.work(&["update", &first, "--after", &held]);
    local.work(&["update", &second, "--after", &first]);
    let dependent = local.add_ref("Dependent");
    local.work(&["update", &dependent, "--after", &held]);
    local.add_ref_under("Child", Some(&dependent));
    // This independent file advances the export cut before the merge.
    local.add_ref("Independent");
    peer.git(&["restore", "--source=HEAD^", "--", &path]);
    let seed = RestoredDependencySeed {
        snapshot: test_support::DirSnapshot::capture(seed_dir.path()),
        second,
        held_id,
        first_id,
        second_id,
    };

    for rename in [None, Some("Incoming second"), Some("Local second")] {
        check_restored_dependencies(&seed, rename, false);
    }
    check_restored_dependencies(&seed, Some("Incoming second"), true);
    check_restored_dependencies(&seed, None, true);
}

// With no rename, only the dependent graph needs to wait. When the peer
// renames Second, Git needs the local graph edit on that same file too.
fn check_restored_dependencies(
    seed: &RestoredDependencySeed,
    expected_title: Option<&str>,
    cycle: bool,
) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(fixture.path(), &seed.snapshot);
    let held_id = seed.held_id;
    let first_id = seed.first_id;
    let second_id = seed.second_id;
    let second = &seed.second;
    let path = format!(".engram/tasks/{}.json", held_id.0);
    let second_path = format!(".engram/tasks/{}.json", second_id.0);
    if expected_title.is_some() {
        let file = peer.data().join(&second_path);
        let incoming = fs::read_to_string(&file)
            .unwrap()
            .replace(r#""title": "Second""#, r#""title": "Incoming second""#);
        fs::write(file, incoming).unwrap();
    }
    if expected_title.is_some() || cycle {
        // The incoming version alone supplies this new relationship,
        // including when an isolated conflict must be opened for Second.
        let mut restored = peer.task_file(held_id);
        let mut prerequisite = restored.clone();
        let added = uuid::Uuid::now_v7();
        prerequisite["id"] = added.to_string().into();
        prerequisite["title"] = "Peer prerequisite".into();
        prerequisite.as_object_mut().unwrap().remove("activity");
        fs::write(
            peer.data().join(format!(".engram/tasks/{added}.json")),
            serde_json::to_vec_pretty(&prerequisite).unwrap(),
        )
        .unwrap();
        restored["prerequisites"] = if cycle {
            // Valid on the peer, but First now requires Held locally.
            serde_json::json!([added, first_id.0])
        } else {
            serde_json::json!([added])
        };
        fs::write(
            peer.data().join(&path),
            serde_json::to_vec(&restored).unwrap(),
        )
        .unwrap();
    }
    if expected_title == Some("Local second") {
        local.work(&["update", second, "--title", "Local second"]);
    }
    peer.commit("Restore held task");
    push(&peer);

    let sync = || {
        let result = sync_cli(&local, &["sync"], &["--no-push"]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        sync_head(&local)
    };
    let prepared = if cycle {
        let cmp = fixture.path().join("cmp-cycle-conflict");
        // Open directly with comparisons; the renamed-cycle variant also
        // checks metadata-only inline redisplay after editing.
        let open = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
        );
        let message = String::from_utf8(open.stderr).unwrap();
        assert!(
            !open.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let conflict = conflict_id_from_stderr(&message);
        let private_rows: Vec<Value> =
            serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap())
                .unwrap();
        let private_held = private_rows
            .iter()
            .find(|row| row["task"] == held_id.0.to_string())
            .unwrap();
        // The agreed copy in the private parent is not a local addition.
        assert_eq!(private_held["base"], Value::Null);
        assert_eq!(private_held["local"], Value::Null);
        let mut incoming: Value =
            serde_json::from_str(private_held["incoming"].as_str().unwrap()).unwrap();
        assert_eq!(incoming, peer.task_file(held_id));
        incoming["prerequisites"]
            .as_array_mut()
            .unwrap()
            .retain(|id| *id != first_id.0.to_string());
        let dir = local.checkout().join(".engram-conflicts").join(&conflict);
        fs::write(
            dir.join(&path),
            serde_json::to_vec_pretty(&incoming).unwrap(),
        )
        .unwrap();
        if expected_title.is_some() {
            // Reconstruct the original graph operands even after editing.
            // The private parent has a temporary copy of Held, the local
            // operand did not. The retry must leave our edit in place and
            // keep inline operands metadata-only.
            let retry = sync_cli(&local, &["sync"], &["--no-push"]);
            let report = String::from_utf8(retry.stderr).unwrap();
            assert!(
                !retry.status.success() && report.contains("--resolve-conflict"),
                "{report}"
            );
            assert_eq!(conflict_id_from_stderr(&report), conflict);
            let (_, details) = report.split_once("git_task_conflicts=").unwrap();
            let rows: Vec<Value> = serde_json::from_str(details).unwrap();
            let held_row = rows
                .iter()
                .find(|row| row["task"] == held_id.0.to_string())
                .unwrap();
            assert_eq!(held_row["operands_omitted"], "metadata_only", "{report}");
            assert!(
                held_row.get("base").is_none()
                    && held_row.get("local").is_none()
                    && held_row.get("incoming").is_none()
            );
            assert_eq!(
                fs::read(dir.join(&path)).unwrap(),
                serde_json::to_vec_pretty(&incoming).unwrap()
            );
        }
        let resolved = sync_cli(
            &local,
            &["sync"],
            &["--resolve-conflict", &conflict, "--no-push"],
        );
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        sync_head(&local)
    } else if expected_title == Some("Local second") {
        let open = sync_cli(&local, &["sync"], &["--no-push"]);
        let message = String::from_utf8(open.stderr).unwrap();
        assert!(
            !open.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let conflict = conflict_id_from_stderr(&message);
        let (_, details) = message.split_once("git_task_conflicts=").unwrap();
        let rows: Value = serde_json::from_str(details).unwrap();
        assert_eq!(
            rows,
            serde_json::json!([{
                "task": second_id.0.to_string(),
                "operands_omitted": "metadata_only",
            }]),
            "{message}"
        );
        assert!(
            !message.contains("Local second") && !message.contains("Incoming second"),
            "{message}"
        );
        let cmp = fixture.path().join("cmp-second-conflict");
        let cmp_out = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
        );
        assert!(!cmp_out.status.success());
        let private_rows: Value =
            serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap())
                .unwrap();
        assert_eq!(private_rows.as_array().unwrap().len(), 1);
        assert_eq!(private_rows[0]["task"], second_id.0.to_string());
        for (side, title) in [
            ("base", "Second"),
            ("local", "Local second"),
            ("incoming", "Incoming second"),
        ] {
            let document: Value =
                serde_json::from_str(private_rows[0][side].as_str().unwrap()).unwrap();
            assert_eq!(document["title"], title);
            if side == "local" {
                assert_eq!(document["prerequisites"], serde_json::json!([first_id.0]));
            }
        }
        let dir = local.checkout().join(".engram-conflicts").join(&conflict);
        fs::write(
            dir.join(&second_path),
            private_rows[0]["local"].as_str().unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
        let resolve = || {
            sync_cli(
                &local,
                &["sync"],
                &["--resolve-conflict", &conflict, "--no-push"],
            )
        };
        let before = sync_head(&local);
        local.work(&["update", second, "--title", "Newer local title"]);
        let stale = resolve();
        let error = String::from_utf8_lossy(&stale.stderr);
        assert!(
            !stale.status.success() && error.contains("stale conflict resolution"),
            "{error}"
        );
        assert_eq!(sync_head(&local), before);
        assert_eq!(local.title(second_id), "Newer local title");
        local.work(&["update", second, "--title", "Local second"]);
        let resolved = resolve();
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        sync_head(&local)
    } else {
        sync()
    };
    assert_eq!(local.title(second_id), expected_title.unwrap_or("Second"));
    let [restored, owner, child, independent] =
        sync_task_ids(&local, ["Held", "Dependent", "Child", "Independent"]);
    assert_eq!(restored, held_id);
    if expected_title.is_some() || cycle {
        let added = sync_task_id(&local, "Peer prerequisite");
        assert_eq!(local.title(added), "Peer prerequisite");
        assert_eq!(
            sync_task_file(&local, held_id)["prerequisites"],
            serde_json::json!([added.0])
        );
    }
    assert_eq!(
        sync_task_file(&local, owner)["prerequisites"],
        serde_json::json!([held_id.0])
    );
    assert_eq!(
        sync_task_file(&local, child)["parent_id"],
        owner.0.to_string()
    );
    assert_eq!(
        sync_task_file(&local, first_id)["prerequisites"],
        serde_json::json!([held_id.0])
    );
    assert_eq!(
        sync_task_file(&local, second_id)["prerequisites"],
        serde_json::json!([first_id.0])
    );

    // Inspect the local side of the merge before the final export.
    let parents = data_worktree::git(
        local.checkout(),
        &["log", "-1", "--merges", "--format=%P", &prepared],
    );
    let parents = std::str::from_utf8(&parents)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(parents[1], peer.head());
    let interim = engram::task_sync::git::read_task_snapshot(
        local.checkout(),
        &ProjectId(PROJECT.into()),
        parents[0],
    )
    .unwrap();
    let tasks = &interim.tree.tasks;
    assert!(tasks.iter().any(|task| task.id == independent));
    if expected_title.is_some() || cycle {
        assert!(tasks.iter().any(|task| task.id == held_id));
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.id == second_id)
                .unwrap()
                .prerequisites,
            vec![first_id]
        );
    } else {
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.id == first_id)
                .unwrap()
                .prerequisites,
            vec![second_id]
        );
        assert!(
            tasks
                .iter()
                .find(|task| task.id == second_id)
                .unwrap()
                .prerequisites
                .is_empty()
        );
    }
    if !cycle && (expected_title.is_none() || expected_title == Some("Local second")) {
        // Verify trailing idempotency on both a clean-merge and a resolved-conflict case.
        assert_eq!(sync(), prepared);
    }
    assert_eq!(remote_tip(&remote), peer.head());
}

struct ReleasedHoldSeeds {
    base: test_support::DirSnapshot,
    removal_ready: test_support::DirSnapshot,
    held: String,
    disputed: String,
    held_id: engram::WorkId,
    task: engram::WorkId,
}

#[test]
fn one_command_opens_an_editable_conflict_after_an_unrelated_hold_is_released() {
    let base_dir = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(base_dir.path());
    let held = local.add_ref("Held");
    let disputed = local.add_ref("Shared");
    claim_for_sync(&local, &held);
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    let [held_id, task] = sync_task_ids(&local, ["Held", "Shared"]);
    let base = test_support::DirSnapshot::capture(base_dir.path());

    // Build the removal + release + peer restoration prefix once for all three
    // removal variants while still exercising the real CLI hold refusal.
    let removal_dir = test_support::temp_home().unwrap();
    let (local, peer, _) = restore_hosts(removal_dir.path(), &base);
    let held_path = format!(".engram/tasks/{}.json", held_id.0);
    peer.git(&["rm", "--", &held_path]);
    peer.commit("Remove held task");
    push(&peer);
    let blocked = sync_cli(&local, &["sync"], &["--no-push"]);
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(local.title(held_id), "Held");
    local.work(&["update", &held, "--release", "--reason", "Ready for import"]);
    local.work(&["update", &disputed, "--title", "Local"]);
    // Restore the same ID on the peer's successor while competing
    // with an unrelated, as yet unexported edit on this host.
    peer.git(&["restore", "--source=HEAD^", "--", &held_path]);
    for (id, title) in [(task, "Incoming"), (held_id, "Released edit")] {
        let mut document = peer.task_file(id);
        document["title"] = title.into();
        fs::write(
            peer.data().join(format!(".engram/tasks/{}.json", id.0)),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();
    }
    peer.commit("Restore held task and edit disputed task");
    push(&peer);
    let seeds = ReleasedHoldSeeds {
        base,
        removal_ready: test_support::DirSnapshot::capture(removal_dir.path()),
        held,
        disputed,
        held_id,
        task,
    };

    check_released_hold_conflict(&seeds, false, None);
    check_released_hold_conflict(&seeds, true, None);
    check_released_hold_conflict(&seeds, true, Some("New dependent"));
    check_released_hold_conflict(&seeds, true, Some("Edited during conflict"));
}

fn check_released_hold_conflict(
    seeds: &ReleasedHoldSeeds,
    removal: bool,
    dependent_title: Option<&str>,
) {
    let fixture = test_support::temp_home().unwrap();
    let held = &seeds.held;
    let disputed = &seeds.disputed;
    let held_id = seeds.held_id;
    let task = seeds.task;
    let (local, peer, remote) = if removal {
        restore_hosts(fixture.path(), &seeds.removal_ready)
    } else {
        let (local, peer, remote) = restore_hosts(fixture.path(), &seeds.base);
        peer.work(&["update", held, "--title", "Released edit"]);
        peer.work(&["update", held, "--priority", "0"]);
        publish_peer_edit(&peer, false, "Edit held task");
        let blocked = sync_cli(&local, &["sync"], &["--no-push"]);
        let error = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            !blocked.status.success() && error.contains("active_run"),
            "{error}"
        );
        assert_eq!(local.title(held_id), "Held");
        local.work(&["update", held, "--release", "--reason", "Ready for import"]);
        local.work(&["update", disputed, "--title", "Local"]);
        peer.work(&["update", disputed, "--title", "Incoming"]);
        publish_peer_edit(&peer, false, "Edit disputed task");
        (local, peer, remote)
    };
    let deferred = if dependent_title.is_some() {
        // This new file stays local until Held is restored. Resolving the
        // independent title must also finish exporting this dependency.
        let dependent = local.add_ref("New dependent");
        local.work(&["update", &dependent, "--after", held]);
        Some(dependent)
    } else {
        local.merge_from(&peer);
        None
    };

    let conflict = if dependent_title.is_none() {
        // Verify private comparison operands on both the non-removal and
        // removal-plus-merge_from variants; the dependent variants below
        // verify inline metadata-only omission.
        let cmp = fixture.path().join("cmp-released-hold");
        let open = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
        );
        let message = String::from_utf8(open.stderr).unwrap();
        assert!(
            !open.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let private_rows: Value =
            serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap())
                .unwrap();
        assert_eq!(private_rows.as_array().unwrap().len(), 1);
        assert_eq!(private_rows[0]["task"], task.0.to_string());
        for (side, title) in [
            ("base", "Shared"),
            ("local", "Local"),
            ("incoming", "Incoming"),
        ] {
            let document: Value =
                serde_json::from_str(private_rows[0][side].as_str().unwrap()).unwrap();
            assert_eq!(document["title"], title);
        }
        conflict_id_from_stderr(&message)
    } else {
        let open = sync_cli(&local, &["sync"], &["--no-push"]);
        let message = String::from_utf8(open.stderr).unwrap();
        assert!(
            !open.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let conflict = conflict_id_from_stderr(&message);
        let (_, details) = message.split_once("git_task_conflicts=").unwrap();
        let rows: Value = serde_json::from_str(details).unwrap();
        assert_eq!(
            rows,
            serde_json::json!([{
                "task": task.0.to_string(),
                "operands_omitted": "metadata_only",
            }])
        );
        assert!(
            !message.contains("\"Local\"") && !message.contains("\"Incoming\""),
            "{message}"
        );
        conflict
    };
    assert_eq!(
        local.title(held_id),
        if removal { "Held" } else { "Released edit" }
    );
    let resolve = |conflict: &str| {
        let dir = local.checkout().join(".engram-conflicts").join(conflict);
        let path = format!(".engram/tasks/{}.json", task.0);
        fs::write(dir.join(&path), sync_file(&local, &path)).unwrap();
        fs::write(
            dir.join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
        sync_cli(
            &local,
            &["sync"],
            &["--resolve-conflict", conflict, "--no-push"],
        )
    };
    let retry = if let (Some(dependent), Some(title)) = (deferred, dependent_title)
        && title != "New dependent"
    {
        // The saved deferral covers only the version planned before
        // opening. A later edit must block until sync plans it again.
        let before = sync_head(&local);
        local.work(&["update", &dependent, "--title", title]);
        let stale = resolve(&conflict);
        let error = String::from_utf8_lossy(&stale.stderr);
        assert!(
            !stale.status.success() && error.contains("local_planning_unpublished"),
            "{error}"
        );
        assert_eq!(sync_head(&local), before);
        let cancel = sync_cli(
            &local,
            &["sync"],
            &["--abort-conflict", &conflict, "--keep-files"],
        );
        assert!(
            cancel.status.success(),
            "{}",
            String::from_utf8_lossy(&cancel.stderr)
        );
        let reopened = sync_cli(&local, &["sync"], &["--no-push"]);
        let report = String::from_utf8(reopened.stderr).unwrap();
        assert!(
            !reopened.status.success() && report.contains("--resolve-conflict"),
            "{report}"
        );
        resolve(&conflict_id_from_stderr(&report))
    } else {
        resolve(&conflict)
    };
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(local.title(task), "Local");
    assert_eq!(local.title(held_id), "Released edit");
    assert_eq!(sync_task_file(&local, held_id)["title"], "Released edit");
    if let Some(title) = dependent_title {
        let dependent = sync_task_id(&local, title);
        assert_eq!(
            sync_task_file(&local, dependent)["prerequisites"],
            serde_json::json!([held_id.0])
        );
        if title == "New dependent" {
            let prepared = sync_head(&local);
            let again = sync_cli(&local, &["sync"], &["--no-push"]);
            assert!(
                again.status.success(),
                "{}",
                String::from_utf8_lossy(&again.stderr)
            );
            assert_eq!(sync_head(&local), prepared);
        }
    }
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn ordinary_sync_rebases_a_live_claim_for_a_peer_title() {
    use engram::work_service::{WorkHandoffInput, WorkUpdateInput};

    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path());
    let [id] = sync_task_ids(&local, ["Shared task"]);
    let task = id.0.to_string();
    let project = ProjectId(PROJECT.into());
    let database = project_database_path(&local.home, &project);
    let store = SqliteStore::open(&database).unwrap();
    local.work(&["claim", &task]);
    local.work(&["note", &task, "Existing local evidence"]);
    local.work(&["update", &task, "--priority", "0"]);
    assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);
    let claim = store.current_work_claim(id).unwrap().unwrap();
    let holder = engram::LocalWorkService::new(
        database.clone(),
        project.clone(),
        "author".into(),
        claim.holder.clone(),
        None,
    );
    let successor = engram::LocalWorkService::new(
        database,
        project.clone(),
        "successor".into(),
        engram::SessionId("successor-session".into()),
        None,
    );
    let offer = |key: &str| {
        holder
            .work_handoff_on(
                Some(&task),
                WorkHandoffInput::Offer {
                    to: "successor-session".into(),
                    ttl_seconds: None,
                    checkpoint_summary: "Pass on the existing work".into(),
                    idempotency_key: key.into(),
                },
                chrono::Utc::now(),
            )
            .unwrap();
    };
    let accept = |key: &str| {
        successor.work_handoff_on(
            Some(&task),
            WorkHandoffInput::Accept {
                idempotency_key: key.into(),
            },
            chrono::Utc::now(),
        )
    };
    offer("original-title-offer");
    let original_offer = store.work_handoff_offers(id).unwrap().pop().unwrap();
    let before = store.current_work_claim(id).unwrap().unwrap();
    let before_item = store.get_work_item(id).unwrap();
    let feed = engram::FeedId::RunExecution(before.run_id);
    let prior_feed = store.work_feed_after(&feed, 0, 100).unwrap();
    assert!(
        prior_feed
            .iter()
            .any(|entry| entry.object_kind == "work_evidence")
    );

    peer.work(&["update", &task, "--title", "Peer title"]);
    let published = run_sync(&peer, &[]);
    assert_eq!(published["pushed"], true);
    let output = plain_sync(&local, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let item = store.get_work_item(id).unwrap();
    assert_eq!(item.title, "Peer title");
    assert_eq!(item.priority, 0);
    assert_eq!(item.active_run_id, before_item.active_run_id);
    assert_eq!(item.acceptance, before_item.acceptance);
    assert_eq!(item.acceptance_bindings, before_item.acceptance_bindings);
    assert_eq!(item.revision, before_item.revision + 1);
    assert_eq!(
        store.current_work_claim(id).unwrap().unwrap(),
        engram::domain::WorkClaim {
            accepted_work_revision: item.revision,
            revision: before.revision + 1,
            ..before.clone()
        }
    );
    assert_eq!(store.work_handoff_offers(id).unwrap(), vec![original_offer]);
    assert!(
        store
            .work_feed_after(&feed, 0, 100)
            .unwrap()
            .starts_with(&prior_feed)
    );

    let tip = remote_tip(&remote);
    let repeated = run_sync(&local, &[]);
    assert_eq!(repeated["local_head"], tip);
    assert_eq!(repeated["pushed"], false);
    assert_eq!(remote_tip(&remote), tip);
    let peer_store = SqliteStore::open(project_database_path(&peer.home, &project)).unwrap();
    assert!(peer_store.current_work_claim(id).unwrap().is_none());

    let stale = accept("accept-stale-title-offer").unwrap_err();
    assert!(
        matches!(
            stale,
            engram::storage::StoreError::WorkRevisionConflict { work, expected, current }
                if work == id && expected == before_item.revision && current == item.revision
        ),
        "{stale}"
    );
    assert_eq!(
        store.current_work_claim(id).unwrap().unwrap().holder,
        before.holder
    );
    holder
        .work_handoff_on(
            Some(&task),
            WorkHandoffInput::Cancel {
                reason: "Prepare a new offer at the imported revision".into(),
                idempotency_key: "cancel-stale-title-offer".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    holder
        .work_update_on(
            Some(&task),
            WorkUpdateInput::Checkpoint {
                summary: "Continue after the title import".into(),
                evidence: None,
                idempotency_key: "checkpoint-after-title-import".into(),
            },
            chrono::Utc::now(),
        )
        .unwrap();
    offer("new-title-offer");
    accept("accept-new-title-offer").unwrap();
    let transferred = store.current_work_claim(id).unwrap().unwrap();
    assert_eq!(transferred.holder.0, "successor-session");
    assert_eq!(transferred.run_id, before.run_id);
    assert_eq!(transferred.accepted_work_revision, item.revision);
    assert_eq!(transferred.fence, before.fence + 1);
}

#[test]
fn active_title_resolution_exports_a_child_beside_another_pending_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let held = local.add_ref("Held");
    let parent = local.add_ref("Parent");
    for task in [&held, &parent] {
        local.work(&["claim", task]);
    }
    publish_seed(&local, &peer, false);
    let [held_id, parent_id] = sync_task_ids(&local, ["Held", "Parent"]);
    peer.work(&["update", &held, "--title", "Peer title"]);
    peer.work(&["update", &parent, "--title", "Peer parent"]);
    publish_peer_edit(&peer, false, "Edit two claimed tasks");
    // The separate folder importer still holds active title edits. Its
    // recorded pending operands exercise ordinary sync on an older hold.
    local.merge_from(&peer);
    let blocked = local.sync("import", &[]);
    assert_eq!(
        blocked.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let pending: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert!(
        pending["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["task"] == held_id.0.to_string() && entry["reason"] == "active_run")
    );
    start_at_confirmed_head(&local);
    let sync = || sync_cli(&local, &["sync"], &["--no-push"]);
    assert_eq!(sync_head(&local), peer.head());
    local.work(&["update", &parent, "--release", "--reason", "Ready for sync"]);
    local.work(&["update", &held, "--title", "Local title"]);
    local.add_ref_under("Unpublished child", Some(&parent));
    local.work(&["note", &held, "Progress before the title conflict"]);
    let store = SqliteStore::open(project_database_path(
        &local.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    let claim = store.current_work_claim(held_id).unwrap().unwrap();
    let feed = engram::FeedId::RunExecution(claim.run_id);
    let prior_feed = store.work_feed_after(&feed, 0, 100).unwrap();

    let opened = sync();
    let message = String::from_utf8_lossy(&opened.stderr);
    assert!(
        !opened.status.success() && message.contains("--resolve-conflict"),
        "{message}"
    );
    let id = conflict_id_from_stderr(&message);
    let rows: Vec<Value> =
        serde_json::from_str(message.split_once("git_task_conflicts=").unwrap().1).unwrap();
    assert_eq!(
        rows,
        vec![serde_json::json!({
            "task": held_id.0.to_string(),
            "operands_omitted": "metadata_only",
        })],
        "{message}"
    );
    assert!(
        !message.contains("Peer title") && !message.contains("Local title"),
        "{message}"
    );
    let cmp = fixture.path().join("cmp-released-child");
    let cmp_out = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
    );
    assert!(!cmp_out.status.success());
    let private_rows: Vec<Value> =
        serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap()).unwrap();
    assert_eq!(private_rows.len(), 1);
    assert_eq!(private_rows[0]["task"], held_id.0.to_string());
    let mut choice: Value =
        serde_json::from_str(private_rows[0]["incoming"].as_str().unwrap()).unwrap();
    assert_eq!(choice["title"], "Peer title");
    choice["title"] = "Chosen title".into();
    let path = local
        .checkout()
        .join(".engram-conflicts")
        .join(&id)
        .join(format!(".engram/tasks/{}.json", held_id.0));
    let resolve = || sync_cli(&local, &["sync"], &["--resolve-conflict", &id, "--no-push"]);
    let tip_before_resolve = sync_head(&local);
    let priority = choice["priority"].clone();
    choice["priority"] = 0.into();
    fs::write(&path, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
    let mixed = resolve();
    let message = String::from_utf8_lossy(&mixed.stderr);
    assert!(
        !mixed.status.success()
            && message.contains("active_run")
            && message.contains(&claim.run_id.0.to_string()),
        "{message}"
    );
    assert_eq!(sync_head(&local), tip_before_resolve);
    assert_eq!(
        store.current_work_claim(held_id).unwrap(),
        Some(claim.clone())
    );
    assert_eq!(local.title(held_id), "Local title");

    choice["priority"] = priority;
    fs::write(&path, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
    let resumed = resolve();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(local.title(held_id), "Chosen title");
    assert_eq!(local.title(parent_id), "Peer parent");
    let child = sync_task_id(&local, "Unpublished child");
    assert_eq!(
        sync_task_file(&local, child)["parent_id"],
        parent_id.0.to_string()
    );
    assert_eq!(sync_task_file(&local, held_id)["title"], "Chosen title");
    let current = store.get_work_item(held_id).unwrap();
    assert_eq!(
        store.current_work_claim(held_id).unwrap().unwrap(),
        engram::domain::WorkClaim {
            accepted_work_revision: current.revision,
            revision: claim.revision + 1,
            ..claim
        }
    );
    assert!(
        store
            .work_feed_after(&feed, 0, 100)
            .unwrap()
            .starts_with(&prior_feed)
    );
    let prepared = sync_head(&local);
    assert!(sync().status.success());
    assert_eq!(sync_head(&local), prepared);
    assert_eq!(remote_tip(&remote), peer.head());
    assert_eq!(run_sync(&local, &[])["pushed"], true);
    assert_eq!(run_sync(&peer, &[])["pushed"], false);
    assert_eq!(peer.title(held_id), "Chosen title");
}

#[test]
fn sync_resolution_rechecks_the_pinned_peer_after_a_new_claim() {
    check_held_resolution_after_a_new_claim(false);
}

#[test]
fn sync_refuses_the_malformed_peer_before_opening_a_held_conflict() {
    check_held_resolution_after_a_new_claim(true);
}

fn check_held_resolution_after_a_new_claim(malformed_peer: bool) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path());
    let id = sync_task_id(&local, "Shared task");
    let task = id.0.to_string();
    let path = format!(".engram/tasks/{task}.json");
    let original: engram::task_sync::TaskDocument =
        serde_json::from_slice(&sync_file(&local, &path)).unwrap();
    let encode = |document: &engram::task_sync::TaskDocument| {
        let mut bytes = serde_json::to_vec_pretty(document).unwrap();
        bytes.push(b'\n');
        bytes
    };

    // A previously received title is pending on one side of a fork.
    local.work(&["claim", &task]);
    let mut older = original.clone();
    older.title = "Deferred title".into();
    fs::write(local.data().join(&path), encode(&older)).unwrap();
    local.commit("Record the earlier incoming title");
    let pending = local.sync("import", &[]);
    let pending_stderr = String::from_utf8_lossy(&pending.stderr);
    assert_eq!(pending.status.code(), Some(3), "{pending_stderr}");
    let pending: Value = serde_json::from_slice(&pending.stdout).unwrap();
    assert_eq!(pending["tasks"][0]["task"], task);
    assert_eq!(pending["tasks"][0]["reason"], "active_run");
    start_at_confirmed_head(&local);
    local.work(&[
        "update",
        &task,
        "--release",
        "--reason",
        "Prepare comparison",
    ]);
    local.work(&["update", &task, "--title", "Local title"]);

    if malformed_peer {
        fs::write(peer.data().join(&path), b"{\"title\":").unwrap();
        peer.commit("Publish a malformed competing task");
        push(&peer);
    } else {
        peer.work(&["update", &task, "--title", "Newer peer title"]);
        peer.work(&["update", &task, "--priority", "0"]);
        publish_peer_edit(&peer, false, "Publish a competing title and priority");
    }
    let remote_before = remote_tip(&remote);
    let opened = plain_sync(&local, &["--no-push"]);
    let message = String::from_utf8_lossy(&opened.stderr);
    if malformed_peer {
        assert!(
            !opened.status.success()
                && message.contains("EOF while parsing a value")
                && !message.contains("--resolve-conflict"),
            "{message}"
        );
        assert_eq!(local.title(id), "Local title");
        assert_eq!(remote_tip(&remote), remote_before);
        return;
    }
    assert!(
        !opened.status.success()
            && message.contains("--resolve-conflict")
            && message.contains(&task),
        "{message}"
    );
    let conflict = conflict_id_from_stderr(&message);
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    let conflict_file = dir.join(&path);
    assert!(
        fs::read_to_string(&conflict_file)
            .unwrap()
            .contains("<<<<<<<")
    );

    local.work(&["claim", &task]);
    let store = SqliteStore::open(project_database_path(
        &local.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    let claim = store.current_work_claim(id).unwrap().unwrap();
    let local_before = sync_head(&local);
    let mut chosen = original;
    chosen.title = "Chosen title preserving the local priority".into();
    let edited = encode(&chosen);
    fs::write(&conflict_file, &edited).unwrap();
    let resolve = || plain_sync(&local, &["--no-push", "--resolve-conflict", &conflict]);
    let refused = resolve();
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success()
            && message.contains("active_run")
            && message.contains(&claim.run_id.0.to_string()),
        "{message}"
    );
    assert_eq!(sync_head(&local), local_before);
    assert_eq!(remote_tip(&remote), remote_before);
    assert_eq!(local.title(id), "Local title");
    assert_eq!(store.current_work_claim(id).unwrap(), Some(claim));
    assert_eq!(fs::read(&conflict_file).unwrap(), edited);

    local.work(&[
        "update",
        &task,
        "--release",
        "--reason",
        "Ready to apply choice",
    ]);
    let resolved = resolve();
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    assert_eq!(local.title(id), chosen.title);
    assert_eq!(store.get_work_item(id).unwrap().priority, chosen.priority);
}

#[test]
fn ordinary_git_title_resolution_checks_both_parents_under_a_live_claim() {
    check_git_title_resolution_under_live_claim([
        GitTitleResolutionCase::TitleOnly,
        GitTitleResolutionCase::MixedPeer,
        GitTitleResolutionCase::MixedChoice,
    ]);
}

#[test]
fn ordinary_git_title_resolution_waits_for_release_if_peer_title_is_empty() {
    check_git_title_resolution_under_live_claim([GitTitleResolutionCase::InvalidPeer]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GitTitleResolutionCase {
    TitleOnly,
    MixedPeer,
    MixedChoice,
    InvalidPeer,
}

fn check_git_title_resolution_under_live_claim(
    cases: impl IntoIterator<Item = GitTitleResolutionCase>,
) {
    for case in cases {
        let mixed_peer = case == GitTitleResolutionCase::MixedPeer;
        let mixed_choice = case == GitTitleResolutionCase::MixedChoice;
        let invalid_peer = case == GitTitleResolutionCase::InvalidPeer;
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = enrolled_hosts(fixture.path());
        let id = sync_task_id(&local, "Shared task");
        let task = id.0.to_string();
        local.work(&["claim", &task]);
        local.work(&["update", &task, "--title", "Local title"]);
        assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);

        if invalid_peer {
            let mut invalid = sync_task_file(&peer, id);
            invalid["title"] = "".into();
            let mut bytes = serde_json::to_vec_pretty(&invalid).unwrap();
            bytes.push(b'\n');
            fs::write(
                peer.data().join(format!(".engram/tasks/{task}.json")),
                bytes,
            )
            .unwrap();
            peer.commit("Publish an empty task title");
            push(&peer);
        } else {
            peer.work(&["update", &task, "--title", "Peer title"]);
            if mixed_peer {
                peer.work(&["update", &task, "--priority", "0"]);
            }
            publish_peer_edit(&peer, false, "Publish the peer change");
        }
        let remote_before = remote_tip(&remote);
        let opened = plain_sync(&local, &["--no-push"]);
        let message = String::from_utf8_lossy(&opened.stderr);
        assert!(
            !opened.status.success()
                && message.contains("--resolve-conflict")
                && message.contains(&task),
            "{message}"
        );
        let conflict = conflict_id_from_stderr(&message);
        let dir = local.checkout().join(".engram-conflicts").join(&conflict);
        let path = dir.join(format!(".engram/tasks/{task}.json"));
        assert!(fs::read_to_string(&path).unwrap().contains("<<<<<<<"));
        let local_before = sync_head(&local);
        let store = SqliteStore::open(project_database_path(
            &local.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap();
        let mut chosen = sync_task_file(&local, id);
        if mixed_choice {
            // A current native document can require no scalar write while
            // still introducing new planning into the pinned resolution.
            local.work(&["update", &task, "--priority", "0"]);
            chosen["priority"] = 0.into();
        } else {
            chosen["title"] = "Chosen title".into();
        }
        let claim = store.current_work_claim(id).unwrap().unwrap();
        let bytes = serde_json::to_vec_pretty(&chosen).unwrap();
        fs::write(&path, &bytes).unwrap();
        fs::write(
            dir.join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
        let resolve = || plain_sync(&local, &["--no-push", "--resolve-conflict", &conflict]);
        let mut resolved = if case == GitTitleResolutionCase::TitleOnly {
            let (output, starts) = traced_sync(
                &local,
                &fixture.path().join("resolve.trace.json"),
                &["--no-push", "--resolve-conflict", &conflict],
            );
            let has = |args: &[String], word: &str| args.iter().any(|arg| arg == word);
            assert_eq!(
                starts.iter().filter(|args| has(args, "merge-tree")).count(),
                1,
                "{starts:?}"
            );
            assert!(
                !starts
                    .iter()
                    .any(|args| has(args, "merge") && has(args, "--no-commit")
                        || has(args, "read-tree") && has(args, "-u")),
                "{starts:?}"
            );
            output
        } else {
            resolve()
        };
        if case != GitTitleResolutionCase::TitleOnly {
            let message = String::from_utf8_lossy(&resolved.stderr);
            assert!(
                !resolved.status.success()
                    && message.contains("active_run")
                    && message.contains(&claim.run_id.0.to_string()),
                "{message}"
            );
            assert_eq!(sync_head(&local), local_before);
            assert_eq!(local.title(id), "Local title");
            assert_eq!(store.current_work_claim(id).unwrap(), Some(claim.clone()));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(remote_tip(&remote), remote_before);
            if mixed_choice {
                assert_eq!(store.get_work_item(id).unwrap().priority, 0);
                continue;
            }
            release_restoration(&local, &task);
            resolved = resolve();
        }
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        assert_eq!(remote_tip(&remote), remote_before);
        assert_eq!(local.title(id), "Chosen title");
        if case == GitTitleResolutionCase::TitleOnly {
            let current = store.get_work_item(id).unwrap();
            assert_eq!(
                store.current_work_claim(id).unwrap().unwrap(),
                engram::domain::WorkClaim {
                    accepted_work_revision: current.revision,
                    revision: claim.revision + 1,
                    ..claim
                }
            );
        }
    }
}

#[test]
fn ordinary_resolution_rechecks_an_edited_automatic_row_on_a_claimed_task() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let claimed = local.add_ref("Claimed task");
    let conflict_task = local.add_ref("Disputed task");
    publish_seed(&local, &peer, false);
    start_at_confirmed_head(&local);
    start_at_confirmed_head(&peer);
    let [id, disputed_id] = sync_task_ids(&local, ["Claimed task", "Disputed task"]);
    local.work(&["claim", &claimed]);
    local.work(&["update", &conflict_task, "--title", "Local choice"]);
    assert_eq!(run_sync(&local, &["--no-push"])["pushed"], false);
    peer.work(&["update", &claimed, "--title", "Peer title"]);
    peer.work(&["update", &claimed, "--priority", "0"]);
    peer.work(&["update", &conflict_task, "--title", "Peer choice"]);
    publish_peer_edit(&peer, false, "Edit both tasks on the peer");
    let remote_before = remote_tip(&remote);
    let opened = plain_sync(&local, &["--no-push"]);
    let message = String::from_utf8_lossy(&opened.stderr);
    assert!(
        !opened.status.success() && message.contains("--resolve-conflict"),
        "{message}"
    );
    let conflict = conflict_id_from_stderr(&message);
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    for path in [
        format!(".engram/tasks/{}.json", disputed_id.0),
        ".engram/project.json".into(),
    ] {
        fs::write(dir.join(&path), sync_file(&local, &path)).unwrap();
    }
    let relative = format!(".engram/tasks/{}.json", id.0);
    let path = dir.join(&relative);
    let mut automatic: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(automatic["title"], "Peer title");
    assert_eq!(automatic["priority"], 0);
    let prior = sync_task_file(&local, id);
    automatic["priority"] = prior["priority"].clone();
    let local_parent = sync_file(&local, &relative);
    let mut reformatted = local_parent.clone();
    reformatted.extend_from_slice(b"\n\n");
    let choices = [
        serde_json::to_vec_pretty(&automatic).unwrap(),
        local_parent,
        reformatted,
    ];

    let store = SqliteStore::open(project_database_path(
        &local.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    let claim = store.current_work_claim(id).unwrap().unwrap();
    let before = sync_head(&local);
    for choice in choices {
        fs::write(&path, &choice).unwrap();
        let refused = plain_sync(&local, &["--no-push", "--resolve-conflict", &conflict]);
        let message = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success()
                && message.contains("active_run")
                && message.contains(&claim.run_id.0.to_string())
                && message.contains(&id.0.to_string()),
            "{message}"
        );
        assert_eq!(sync_head(&local), before);
        assert_eq!(remote_tip(&remote), remote_before);
        assert_eq!(local.title(id), "Claimed task");
        assert_eq!(store.current_work_claim(id).unwrap(), Some(claim.clone()));
        assert_eq!(fs::read(&path).unwrap(), choice);
    }
}

#[test]
fn released_title_and_peer_prerequisite_merge_without_an_editor() {
    check_released_prerequisite(false, false);
}

#[test]
fn released_restricted_task_uses_exportable_history_and_rechecks_the_original_capture() {
    let seed_dir = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(seed_dir.path());
    let held = local.add_ref("Held");
    let prerequisite = local.add_ref("Prerequisite");
    claim_for_sync(&local, &held);
    local.work(&["note", &held, "Previously shared"]);
    local.receipt("export", &NOTES_A);
    local.publish("Seed a shared note");
    push(&local);
    start_at_confirmed_head(&local);
    let [id, required] = sync_task_ids(&local, ["Held", "Prerequisite"]);
    peer.merge_from(&local);
    peer.receipt("import", &["--empty-basis"]);
    peer.work(&["update", &held, "--after", &prerequisite]);
    let snapshot = test_support::DirSnapshot::capture(seed_dir.path());

    for competing in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = restore_hosts(fixture.path(), &snapshot);
        if competing {
            peer.work(&["update", &held, "--title", "Peer title"]);
        }
        peer.receipt("export", &NOTES_B);
        peer.publish("Change planning while the task is claimed");
        push(&peer);
        let blocked = sync_cli(&local, &["sync"], &["--no-push"]);
        let error = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            !blocked.status.success() && error.contains("active_run"),
            "{error}"
        );
        assert_eq!(sync_head(&local), peer.head());
        assert_eq!(
            sync_task_file(&local, id)["notes"][0]["body"],
            "Previously shared"
        );
        local.work(&["update", &held, "--label", "restricted"]);
        if competing {
            local.work(&["update", &held, "--title", "Local title"]);
        }
        release_restoration(&local, &held);

        let mut output = sync_cli(&local, &["sync"], &["--no-push"]);
        if competing {
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && message.contains("--resolve-conflict"),
                "{message}"
            );
            let conflict = conflict_id_from_stderr(&message);
            let rows: Vec<Value> =
                serde_json::from_str(message.split_once("git_task_conflicts=").unwrap().1).unwrap();
            assert_eq!(
                rows,
                vec![serde_json::json!({
                    "task": id.0.to_string(),
                    "operands_omitted": "metadata_only",
                })]
            );
            assert!(
                !message.contains("Local title") && !message.contains("Peer title"),
                "{message}"
            );
            let cmp = fixture.path().join("cmp-restricted-history");
            let cmp_out = sync_cli(
                &local,
                &["sync"],
                &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
            );
            assert!(!cmp_out.status.success());
            let private_rows: Vec<Value> =
                serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap())
                    .unwrap();
            let mut choice: Value =
                serde_json::from_str(private_rows[0]["local"].as_str().unwrap()).unwrap();
            assert_eq!(choice["title"], "Local title");
            assert!(choice.get("notes").is_none() && choice.get("activity").is_none());
            choice["prerequisites"] = serde_json::json!([required.0]);
            let file = local
                .checkout()
                .join(".engram-conflicts")
                .join(&conflict)
                .join(format!(".engram/tasks/{}.json", id.0));
            fs::write(file, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
            output = sync_cli(
                &local,
                &["sync"],
                &["--resolve-conflict", &conflict, "--no-push"],
            );
        }
        assert!(
            output.status.success(),
            "competing={competing} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc = sync_task_file(&local, id);
        assert_eq!(doc["title"], if competing { "Local title" } else { "Held" });
        assert_eq!(doc["labels"], serde_json::json!(["restricted"]));
        assert_eq!(doc["prerequisites"], serde_json::json!([required.0]));
        assert!(doc.get("notes").is_none() && doc.get("activity").is_none());
        let prepared = sync_head(&local);
        assert_eq!(run_sync(&local, &["--no-push"])["local_head"], prepared);
        assert_eq!(remote_tip(&remote), peer.head());
    }
}

#[test]
fn released_planning_accepts_first_peer_memory_enablement() {
    check_released_prerequisite(true, false);
    check_released_prerequisite(true, true);
}

fn check_released_prerequisite(enable_memories: bool, competing_title: bool) {
    static SEED: OnceLock<(
        test_support::DirSnapshot,
        String,
        engram::WorkId,
        engram::WorkId,
    )> = OnceLock::new();
    let (snapshot, held, held_id, prerequisite_id) = SEED.get_or_init(|| {
        let seed = test_support::temp_home().unwrap();
        let (local, peer, _) = new_hosts(seed.path());
        let held = local.add_ref("Held");
        let prerequisite = local.add_ref("Prerequisite");
        claim_for_sync(&local, &held);
        publish_seed(&local, &peer, false);
        start_at_confirmed_head(&local);
        let [held_id, prerequisite_id] = sync_task_ids(&local, ["Held", "Prerequisite"]);
        peer.work(&["update", &held, "--after", &prerequisite]);
        publish_peer_edit(&peer, false, "Add prerequisite during the claim");
        (
            test_support::DirSnapshot::capture(seed.path()),
            held,
            held_id,
            prerequisite_id,
        )
    });

    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(fixture.path(), snapshot);
    let held_id = *held_id;
    let prerequisite_id = *prerequisite_id;
    let sync = || sync_cli(&local, &["sync"], &["--no-push"]);
    let strict = enable_memories && !competing_title;
    let blocked = if strict {
        sync_cli(&local, &["sync"], &["--require-full-apply", "--no-push"])
    } else {
        sync()
    };
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(sync_head(&local), peer.head());
    local.work(&["update", held, "--title", "Local title"]);
    local.work(&["update", held, "--release", "--reason", "Ready for sync"]);

    if strict {
        // A retry cannot opt in locally, even after the hold clears.
        // The subsequent flagless retry must still accept peer enablement.
        let before = sync_head(&local);
        let (output, commands) = traced_sync(
            &local,
            &fixture.path().join("wider.jsonl"),
            &["--include-memories"],
        );
        assert!(!output.status.success(), "{output:?}");
        let refusal: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(refusal["publication"], "blocked");
        assert_eq!(refusal["push_attempts"], 0);
        assert!(String::from_utf8_lossy(&output.stderr).contains("without --include-memories"));
        assert!(!commands.iter().flatten().any(|word| word == "push"));
        assert_eq!(sync_head(&local), before);
        assert_eq!(remote_tip(&remote), before);
    }
    if enable_memories {
        peer.work(&["remember", "First peer rule", "--key", "peer-rule"]);
        if competing_title {
            peer.work(&["update", held, "--title", "Peer title"]);
        }
        assert_eq!(run_sync(&peer, &["--include-memories"])["pushed"], true);
    }
    let peer_tip = sync_head(&peer);
    let mut merged = sync();
    if competing_title {
        let message = String::from_utf8_lossy(&merged.stderr);
        assert!(
            !merged.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let conflict = conflict_id_from_stderr(&message);
        let path = local
            .checkout()
            .join(".engram-conflicts")
            .join(&conflict)
            .join(format!(".engram/tasks/{}.json", held_id.0));
        let markers = fs::read_to_string(&path).unwrap();
        assert!(
            markers.contains("Local title") && markers.contains("Peer title"),
            "{markers}"
        );
        let mut choice = sync_task_file(&peer, held_id);
        choice["title"] = Value::from("Resolved title");
        fs::write(path, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
        merged = sync_cli(
            &local,
            &["sync"],
            &["--resolve-conflict", &conflict, "--no-push"],
        );
    }
    assert!(
        merged.status.success(),
        "{}",
        String::from_utf8_lossy(&merged.stderr)
    );
    if enable_memories {
        assert_eq!(memory_body(&local, "peer-rule"), "First peer rule");
        let head = ".engram/memories/peer-rule/head.json";
        assert_eq!(sync_file(&local, head), sync_file(&peer, head));
    }
    let title = if competing_title {
        "Resolved title"
    } else {
        "Local title"
    };
    assert_eq!(local.title(held_id), title);
    let doc = sync_task_file(&local, held_id);
    assert_eq!(doc["title"], title);
    assert_eq!(doc["prerequisites"], serde_json::json!([prerequisite_id.0]));
    let prepared = sync_head(&local);
    if strict {
        assert!(sync().status.success());
        assert_eq!(sync_head(&local), prepared);
    } else {
        assert_eq!(run_sync(&local, &["--no-push"])["local_head"], prepared);
    }
    assert_eq!(remote_tip(&remote), peer_tip);
    if strict {
        let receipt = run_sync(&local, &[]);
        assert_eq!(receipt["publication"], "pushed");
        assert_eq!(receipt["push_attempts"], 1);
        assert_eq!(remote_tip(&remote), prepared);
    }
}

struct RetainedComparisonSeed {
    snapshot: test_support::DirSnapshot,
    held: engram::WorkId,
    sibling: engram::WorkId,
    tip: String,
}

#[test]
fn one_command_keeps_the_comparison_for_a_retained_task_edited_on_both_hosts() {
    let seed_dir = test_support::temp_home().unwrap();
    let (local, _peer, remote, held, sibling) = retained_planning_hosts(seed_dir.path(), true);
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
    assert_eq!(
        inline,
        vec![serde_json::json!({
            "task": held_ref,
            "operands_omitted": "metadata_only",
        })]
    );
    assert!(
        !error.contains("Local  title") && !error.contains("Held on peer"),
        "{error}"
    );

    let directory = seed_dir.path().join("comparison");
    let output = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", directory.to_str().unwrap()],
    );
    assert!(!output.status.success(), "{output:?}");
    for diagnostic in [error.as_str(), &String::from_utf8_lossy(&output.stderr)] {
        assert!(diagnostic.contains("release"), "{diagnostic}");
        assert!(!diagnostic.contains("--task-resolution"), "{diagnostic}");
    }
    let manifest = directory.join(&tip).join("resolution.json");
    let comparison: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    let overlaps = comparison["overlaps"].as_array().unwrap();
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0]["task"], held_ref);
    assert_eq!(overlaps[0]["local"]["title"], "Local  title");
    assert_eq!(overlaps[0]["incoming"]["title"], "Held on peer");
    assert_eq!(remote_tip(&remote), tip);
    assert_eq!(sync_head(&local), tip);
    assert_eq!(local.title(held), "Local  title");
    assert!(!error.contains("--resolve-conflict"), "{error}");

    local.work(&[
        "update",
        &held_ref,
        "--release",
        "--reason",
        "Compare the edits",
    ]);
    let seed = RetainedComparisonSeed {
        snapshot: test_support::DirSnapshot::capture(seed_dir.path()),
        held,
        sibling,
        tip,
    };

    for advanced in [false, true] {
        check_retained_comparison(&seed, advanced);
    }
}

fn check_retained_comparison(seed: &RetainedComparisonSeed, advanced: bool) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(fixture.path(), &seed.snapshot);
    let held = seed.held;
    let sibling = seed.sibling;
    let held_ref = held.0.to_string();
    let tip = &seed.tip;
    if advanced {
        peer.add_ref("Peer addition after release");
        publish_peer_edit(&peer, true, "Advance the checkout beside the held edit");
        local.merge_from(&peer);
    }
    let open = |ours: &str, name: &str, verify_retry: bool| {
        let saved = fixture.path().join(name);
        let output = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", saved.to_str().unwrap()],
        );
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            !output.status.success() && message.contains("--resolve-conflict"),
            "{message}"
        );
        let id = conflict_id_from_stderr(&message);
        let private_rows = |directory: &Path, diagnostic: &str| {
            assert!(diagnostic.contains(&id) && diagnostic.contains(&held_ref));
            for body in [
                ours,
                "Held on peer",
                "git_task_conflicts=",
                "task_text_overlaps=",
            ] {
                assert!(!diagnostic.contains(body), "{diagnostic}");
            }
            let bytes = fs::read(directory.join("git_task_conflicts.json")).unwrap();
            serde_json::from_slice::<Vec<Value>>(&bytes).unwrap()
        };
        let rows = private_rows(&saved, &message);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["task"], held_ref);
        for (side, title) in [
            ("base", "Held"),
            ("local", ours),
            ("incoming", "Held on peer"),
        ] {
            let doc: Value = serde_json::from_str(rows[0][side].as_str().unwrap()).unwrap();
            assert_eq!(doc["title"], title);
        }
        let mut choice: Value =
            serde_json::from_str(rows[0]["incoming"].as_str().unwrap()).unwrap();
        choice["title"] = Value::from("Resolved planning");
        let file = local
            .checkout()
            .join(".engram-conflicts")
            .join(&id)
            .join(format!(".engram/tasks/{held_ref}.json"));
        fs::write(&file, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
        if verify_retry {
            let retry_dir = saved.with_extension("retry");
            let mut flags = vec!["--no-push"];
            if advanced {
                flags.extend(["--comparison-dir", retry_dir.to_str().unwrap()]);
            }
            let retry = sync_cli(&local, &["sync"], &flags);
            assert!(!retry.status.success());
            let report = String::from_utf8(retry.stderr).unwrap();
            if advanced {
                let redisplayed = private_rows(&retry_dir, &report);
                assert_eq!(redisplayed, rows);
            } else {
                let redisplayed: Vec<Value> =
                    serde_json::from_str(report.split_once("git_task_conflicts=").unwrap().1)
                        .unwrap();
                assert_eq!(
                    redisplayed,
                    vec![serde_json::json!({
                        "task": held_ref,
                        "operands_omitted": "metadata_only",
                    })]
                );
                assert!(
                    !report.contains(ours) && !report.contains("Held on peer"),
                    "{report}"
                );
            }
            assert_eq!(
                fs::read(&file).unwrap(),
                serde_json::to_vec_pretty(&choice).unwrap()
            );
        }
        id
    };
    let resolve = |id: &str| sync_cli(&local, &["sync"], &["--resolve-conflict", id, "--no-push"]);
    let id = open("Local  title", "released", true);
    let resolved = if advanced {
        // Exercise stale-resolution refusal, --abort-conflict --keep-files and
        // reopening with a newer local title on the harder moved-checkout case.
        local.work(&["update", &held_ref, "--title", "Later local title"]);
        let stale = resolve(&id);
        let message = String::from_utf8(stale.stderr).unwrap();
        assert!(
            !stale.status.success() && message.contains("--keep-files"),
            "{message}"
        );
        assert_eq!(sync_head(&local), *tip);
        assert_eq!(local.title(held), "Later local title");
        let abort = sync_cli(
            &local,
            &["sync"],
            &["--abort-conflict", &id, "--keep-files"],
        );
        assert!(
            abort.status.success(),
            "{}",
            String::from_utf8_lossy(&abort.stderr)
        );
        resolve(&open("Later local title", "reopened", false))
    } else {
        resolve(&id)
    };
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    assert_eq!(local.title(held), "Resolved planning");
    assert_eq!(
        sync_task_file(&local, held)["prerequisites"],
        serde_json::json!([sibling.0])
    );
    sync_task_id(&local, "Independent change");
    if !advanced {
        let prepared = sync_head(&local);
        let retry = sync_cli(&local, &["sync"], &["--no-push"]);
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
        assert_eq!(sync_head(&local), prepared);
    }
    assert_eq!(remote_tip(&remote), peer.head());
    if advanced {
        let added = sync_task_id(&local, "Peer addition after release");
        assert_eq!(local.title(added), "Peer addition after release");
    }
}

fn stage_pending_restoration(
    local: &Host,
    peer: &Host,
    held: &str,
    local_title: Option<&str>,
) -> engram::WorkId {
    claim_for_sync(local, held);
    publish_seed(local, peer, false);
    start_at_confirmed_head(local);
    let id = sync_task_id(local, "Held");
    let path = format!(".engram/tasks/{}.json", id.0);
    peer.git(&["rm", "--", &path]);
    peer.commit("Remove held task");
    push(peer);
    let blocked = sync_cli(local, &["sync"], &["--no-push"]);
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success() && error.contains("active_run"),
        "{error}"
    );
    assert_eq!(sync_head(local), peer.head());

    if let Some(title) = local_title {
        local.work(&["update", held, "--title", title]);
    }
    peer.git(&["restore", "--source=HEAD^", "--", &path]);
    id
}

fn release_restoration(local: &Host, held: &str) {
    local.work(&["update", held, "--release", "--reason", "Ready for sync"]);
}

#[test]
fn resolving_a_cycle_preserves_an_untouched_restoration_and_local_edit() {
    check_cycle_beside_restoration(Some("Local edit"), None);
}

#[test]
fn resolving_a_cycle_admits_a_peer_rename_of_an_untouched_restoration() {
    check_cycle_beside_restoration(None, Some("New peer title"));
}

fn check_cycle_beside_restoration(local_title: Option<&str>, peer_advance: Option<&str>) {
    static SEED: OnceLock<(
        test_support::DirSnapshot,
        String,
        engram::WorkId,
        engram::WorkId,
        engram::WorkId,
    )> = OnceLock::new();
    let (snapshot, held, id, first_id, second_id) = SEED.get_or_init(|| {
        let seed = test_support::temp_home().unwrap();
        let (local, peer, _) = new_hosts(seed.path());
        let held = local.add_ref("Held");
        let first = local.add_ref("First");
        let second = local.add_ref("Second");
        let id = stage_pending_restoration(&local, &peer, &held, None);
        release_restoration(&local, &held);
        let [first_id, second_id] = sync_task_ids(&local, ["First", "Second"]);
        local.work(&["update", &first, "--after", &second]);
        let second_path = format!(".engram/tasks/{}.json", second_id.0);
        let mut doc = peer.task_file(second_id);
        doc["prerequisites"] = serde_json::json!([first_id.0]);
        fs::write(
            peer.data().join(&second_path),
            serde_json::to_vec_pretty(&doc).unwrap(),
        )
        .unwrap();
        peer.commit("Restore Held and introduce the opposite prerequisite");
        push(&peer);
        (
            test_support::DirSnapshot::capture(seed.path()),
            held,
            id,
            first_id,
            second_id,
        )
    });

    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(fixture.path(), snapshot);
    let id = *id;
    let first_id = *first_id;
    let second_id = *second_id;
    if let Some(title) = local_title {
        local.work(&["update", held, "--title", title]);
    }
    let second_path = format!(".engram/tasks/{}.json", second_id.0);

    let directory = fixture.path().join("graph");
    let open = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", directory.to_str().unwrap()],
    );
    let message = String::from_utf8_lossy(&open.stderr);
    assert!(
        !open.status.success() && message.contains("--resolve-conflict"),
        "{message}"
    );
    let conflict = conflict_id_from_stderr(&message);
    assert!(!message.contains("git_task_conflicts="), "{message}");
    assert!(
        message.contains("failed validation") && message.contains("validation.json"),
        "{message}"
    );
    let detail: String =
        serde_json::from_slice(&fs::read(directory.join("validation.json")).unwrap()).unwrap();
    assert!(
        !detail.is_empty() && !message.contains(&detail),
        "{message}"
    );
    let rows: Vec<Value> =
        serde_json::from_slice(&fs::read(directory.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    for task in [id, first_id, second_id] {
        assert!(
            rows.iter().any(|row| row["task"] == task.0.to_string()),
            "{message}"
        );
    }
    // Fix only Second. Held is visible for graph review but has no
    // operator choice that could compete with either host's title.
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    fs::copy(local.data().join(&second_path), dir.join(&second_path)).unwrap();
    if local_title.is_some() {
        // Redisplay the original constraint even after the edit fixed it.
        let retry_dir = fixture.path().join("graph-retry");
        let retry = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", retry_dir.to_str().unwrap()],
        );
        let report = String::from_utf8_lossy(&retry.stderr);
        assert!(
            !retry.status.success() && report.contains(&conflict),
            "{report}"
        );
        let reason: String =
            serde_json::from_slice(&fs::read(retry_dir.join("validation.json")).unwrap()).unwrap();
        assert!(
            reason.contains("cycle") && !report.contains(&reason),
            "{reason} {report}"
        );
        assert_eq!(
            fs::read(dir.join(&second_path)).unwrap(),
            fs::read(local.data().join(&second_path)).unwrap()
        );
    }
    if let Some(title) = peer_advance {
        let mut restored = peer.task_file(id);
        restored["title"] = title.into();
        fs::write(
            peer.data().join(format!(".engram/tasks/{}.json", id.0)),
            serde_json::to_vec_pretty(&restored).unwrap(),
        )
        .unwrap();
        peer.commit("Rename the restored task while the cycle is being resolved");
        push(&peer);
    }
    let resolved = sync_cli(
        &local,
        &["sync"],
        &["--resolve-conflict", &conflict, "--no-push"],
    );
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let expected = local_title.or(peer_advance).unwrap();
    assert_eq!(local.title(id), expected);
    assert_eq!(sync_task_id(&local, expected), id);
    assert_eq!(
        sync_task_file(&local, first_id)["prerequisites"],
        serde_json::json!([second_id.0])
    );
    assert_eq!(
        sync_task_file(&local, second_id)["prerequisites"],
        local.task_file(second_id)["prerequisites"]
    );
    let prepared = sync_head(&local);
    assert!(sync_cli(&local, &["sync"], &["--no-push"]).status.success());
    assert_eq!(sync_head(&local), prepared);
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn released_restoration_merges_compatible_edits_and_exports_a_deferred_dependent() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let held = local.add_ref("Held");
    local.add_ref("Prerequisite");
    let id = stage_pending_restoration(&local, &peer, &held, Some("Local title"));
    release_restoration(&local, &held);
    let dependent = local.add_ref("Dependent");
    local.work(&["update", &dependent, "--after", &held]);

    let prerequisite = sync_task_id(&peer, "Prerequisite");
    // Keep the exporter's field order so Git sees only the new edge.
    let path = peer.data().join(format!(".engram/tasks/{}.json", id.0));
    let mut restored: engram::task_sync::TaskDocument =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    restored.prerequisites.push(prerequisite);
    let mut bytes = serde_json::to_vec_pretty(&restored).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();
    peer.commit("Restore held task with a prerequisite");
    push(&peer);

    let sync = || sync_cli(&local, &["sync"], &["--no-push"]);
    let merged = sync();
    assert!(
        merged.status.success(),
        "{}",
        String::from_utf8_lossy(&merged.stderr)
    );
    let [renamed, child] = sync_task_ids(&local, ["Local title", "Dependent"]);
    assert_eq!(renamed, id);
    assert_eq!(local.title(id), "Local title");
    assert_eq!(
        sync_task_file(&local, id)["prerequisites"],
        serde_json::json!([prerequisite.0])
    );
    assert_eq!(
        sync_task_file(&local, child)["prerequisites"],
        serde_json::json!([id.0])
    );
    let prepared = sync_head(&local);
    assert!(sync().status.success());
    assert_eq!(sync_head(&local), prepared);
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn released_edit_survives_a_peer_restoration_after_pending_deletion() {
    let base_dir = test_support::temp_home().unwrap();
    let (local, peer, _) = new_hosts(base_dir.path());
    let held = local.add_ref("Held");
    let id = stage_pending_restoration(&local, &peer, &held, Some("Local edit"));
    let dependent = local.add_ref("Dependent");
    local.work(&["update", &dependent, "--after", &held]);
    let path = format!(".engram/tasks/{}.json", id.0);
    let base_snapshot = test_support::DirSnapshot::capture(base_dir.path());

    let competing_dir = test_support::temp_home().unwrap();
    let (_local, peer, _) = restore_hosts(competing_dir.path(), &base_snapshot);
    let mut doc = peer.task_file(id);
    doc["title"] = "Peer edit".into();
    fs::write(
        peer.data().join(&path),
        serde_json::to_vec_pretty(&doc).unwrap(),
    )
    .unwrap();
    peer.commit("Restore the pending task");
    push(&peer);
    let competing_snapshot = test_support::DirSnapshot::capture(competing_dir.path());

    for (competing, advanced) in [(false, false), (true, false), (true, true)] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = if competing {
            restore_hosts(fixture.path(), &competing_snapshot)
        } else {
            let (local, peer, remote) = restore_hosts(fixture.path(), &base_snapshot);
            peer.commit("Restore the pending task");
            push(&peer);
            (local, peer, remote)
        };

        if advanced {
            local.merge_from(&peer);
        }
        // The restoration is already available, but SQLite still has
        // a live claimant and its unpublished title. Retry after release
        // with the same two operands, including a competing peer edit.
        let before = sync_head(&local);
        let mut flags = vec!["--no-push"];
        let directory = fixture.path().join("private-hold");
        if competing {
            flags.extend(["--comparison-dir", directory.to_str().unwrap()]);
        }
        let blocked = sync_cli(&local, &["sync"], &flags);
        let message = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            !blocked.status.success()
                && message.contains("active_run")
                && message.contains("release")
                && message.contains(&id.0.to_string())
                && !message.contains("--rebuild")
                && !message.contains("--resolve-conflict")
                && !message.contains("Local edit")
                && !message.contains("Peer edit"),
            "{message}"
        );
        assert!(!message.contains("--task-resolution"), "{message}");
        assert!(blocked.stdout.is_empty());
        if competing {
            let folder = directory.join(peer.head());
            let manifest: Value =
                serde_json::from_slice(&fs::read(folder.join("resolution.json")).unwrap()).unwrap();
            let overlaps = manifest["overlaps"].as_array().unwrap();
            assert_eq!(overlaps.len(), 1);
            let row = &overlaps[0];
            assert_eq!(row["task"], id.0.to_string());
            assert_eq!(row["incoming_commit"], peer.head());
            for (side, title) in [
                ("base", "Held"),
                ("local", "Local edit"),
                ("incoming", "Peer edit"),
            ] {
                let bytes = fs::read(folder.join(side).join(format!("{}.json", id.0))).unwrap();
                let doc: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(doc["title"], title);
                assert_eq!(doc, row[side]);
            }
            if !advanced {
                // With no comparison directory, report the same bounded
                // operands inline while the claim is still live.
                let retry = sync_cli(&local, &["sync"], &["--no-push"]);
                let report = String::from_utf8_lossy(&retry.stderr);
                assert!(
                    !retry.status.success()
                        && report.contains("active_run")
                        && report.contains("release")
                        && !report.contains("--task-resolution")
                        && !report.contains("--resolve-conflict")
                        && !report.contains("--rebuild"),
                    "{report}"
                );
                let (_, json) = report.split_once("task_text_overlaps=").unwrap();
                let inline: Vec<Value> =
                    serde::Deserialize::deserialize(&mut serde_json::Deserializer::from_str(json))
                        .unwrap();
                assert_eq!(
                    inline,
                    vec![serde_json::json!({
                        "task": id.0.to_string(),
                        "operands_omitted": "metadata_only",
                    })]
                );
                assert!(
                    !report.contains("Local edit") && !report.contains("Peer edit"),
                    "{report}"
                );
            }
            assert_eq!(overlaps.len(), 1);
        } else {
            assert!(!message.contains("task_text_overlaps="), "{message}");
        }
        assert_eq!(sync_head(&local), before);
        assert_eq!(local.title(id), "Local edit");
        assert_eq!(remote_tip(&remote), peer.head());
        release_restoration(&local, &held);

        let cmp = fixture.path().join("cmp-restoration-conflict");
        let mut output = if competing && advanced {
            // The non-advanced competing case already checks inline omission
            // before --comparison-dir; open directly with comparisons here.
            sync_cli(
                &local,
                &["sync"],
                &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
            )
        } else {
            sync_cli(&local, &["sync"], &["--no-push"])
        };
        let expected = if competing {
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && message.contains("--resolve-conflict"),
                "{message}"
            );
            let conflict = conflict_id_from_stderr(&message);
            if !advanced {
                let details = message.split_once("git_task_conflicts=").unwrap().1;
                let rows: Vec<Value> = serde_json::from_str(details).unwrap();
                assert_eq!(
                    rows,
                    vec![serde_json::json!({
                        "task": id.0.to_string(),
                        "operands_omitted": "metadata_only",
                    })]
                );
                assert!(
                    !message.contains("Local edit") && !message.contains("Peer edit"),
                    "{message}"
                );
                let cmp_out = sync_cli(
                    &local,
                    &["sync"],
                    &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
                );
                assert!(!cmp_out.status.success());
            }
            let private_rows: Vec<Value> =
                serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap())
                    .unwrap();
            assert_eq!(private_rows.len(), 1);
            assert_eq!(private_rows[0]["task"], id.0.to_string());
            let doc = |side: &str| {
                serde_json::from_str::<Value>(private_rows[0][side].as_str().unwrap()).unwrap()
            };
            assert_eq!(doc("base")["title"], "Held");
            assert_eq!(doc("local")["title"], "Local edit");
            let mut choice = doc("incoming");
            assert_eq!(choice["title"], "Peer edit");
            choice["title"] = "Resolved edit".into();
            let file = local
                .checkout()
                .join(".engram-conflicts")
                .join(&conflict)
                .join(&path);
            fs::write(file, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
            output = sync_cli(
                &local,
                &["sync"],
                &["--resolve-conflict", &conflict, "--no-push"],
            );
            "Resolved edit"
        } else {
            "Local edit"
        };
        assert!(
            output.status.success(),
            "competing={competing} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(local.title(id), expected);
        assert_eq!(sync_task_file(&local, id)["title"], expected);
        assert_eq!(
            sync_task_file(&local, sync_task_id(&local, "Dependent"))["prerequisites"],
            serde_json::json!([id.0])
        );
        if !advanced {
            let prepared = sync_head(&local);
            assert!(sync_cli(&local, &["sync"], &["--no-push"]).status.success());
            assert_eq!(sync_head(&local), prepared);
        }
        assert_eq!(remote_tip(&remote), peer.head());
    }
}

struct ReleasedOverlapSeed {
    snapshot: test_support::DirSnapshot,
    held: engram::WorkId,
    sibling: engram::WorkId,
    before: String,
}

fn prepare_released_overlap_seed(prepare_first: bool) -> ReleasedOverlapSeed {
    let seed_dir = test_support::temp_home().unwrap();
    let (local, peer, _remote, held, sibling) = retained_planning_hosts(seed_dir.path(), false);
    let sibling_ref = sibling.0.to_string();
    local.work(&["update", &sibling_ref, "--title", "Private sibling"]);
    if prepare_first {
        let prepared = sync_cli(&local, &["sync"], &["--no-push"]);
        assert_eq!(prepared.status.code(), Some(3), "{prepared:?}");
    }
    let before = sync_head(&local);
    assert_eq!(before != peer.head(), prepare_first);

    let id = held.0.to_string();
    local.work(&["update", &id, "--title", "Local edit"]);
    local.work(&["update", &id, "--release", "--reason", "Ready for sync"]);
    peer.work(&["update", &sibling_ref, "--title", "Incoming sibling"]);
    publish_peer_edit(&peer, false, "Compete with private sibling edit");
    ReleasedOverlapSeed {
        snapshot: test_support::DirSnapshot::capture(seed_dir.path()),
        held,
        sibling,
        before,
    }
}

#[test]
fn released_overlap_and_private_conflict_share_one_editable_continuation() {
    let seed = prepare_released_overlap_seed(true);
    for reverted in [false, true] {
        check_released_overlap_and_private_conflict(&seed, reverted, true);
    }
}

#[test]
fn released_retry_includes_unexported_sibling_conflicts_before_import() {
    let seed = prepare_released_overlap_seed(false);
    for reverted in [false, true] {
        check_released_overlap_and_private_conflict(&seed, reverted, false);
    }
}

fn check_released_overlap_and_private_conflict(
    seed: &ReleasedOverlapSeed,
    reverted: bool,
    prepare_first: bool,
) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = restore_hosts(fixture.path(), &seed.snapshot);
    let held = seed.held;
    let sibling_id = seed.sibling;
    let sibling = sibling_id.0.to_string();
    let before = &seed.before;
    let id = held.0.to_string();

    if reverted {
        let path = format!(".engram/tasks/{id}.json");
        fs::copy(local.data().join(&path), peer.data().join(&path)).unwrap();
        peer.commit("Retract the held change alongside the sibling conflict");
        push(&peer);
    }
    let cmp = fixture.path().join("cmp-shared-continuation");
    let output = if reverted {
        sync_cli(&local, &["sync"], &["--no-push"])
    } else {
        // Open directly with comparisons; the retry below without
        // --comparison-dir verifies metadata-only inline conflict output.
        sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
        )
    };
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{message}");
    assert!(message.contains("--resolve-conflict"), "{message}");
    let tip = sync_head(&local);
    assert_eq!(tip == *before, prepare_first);
    assert_eq!(
        sync_task_file(&local, sibling_id)["title"],
        "Private sibling"
    );
    let conflict = conflict_id_from_stderr(&message);
    if reverted {
        let details = message.split_once("git_task_conflicts=").unwrap().1;
        let rows: Vec<Value> = serde_json::from_str(details).unwrap();
        assert_eq!(rows.len(), 1, "{message}");
        assert_eq!(rows[0]["task"], sibling);
        assert_eq!(rows[0]["operands_omitted"], "metadata_only", "{message}");
        assert!(
            rows[0].get("base").is_none()
                && rows[0].get("local").is_none()
                && rows[0].get("incoming").is_none()
        );
        assert!(
            !message.contains("Local edit")
                && !message.contains("Private sibling")
                && !message.contains("Incoming sibling"),
            "{message}"
        );
        let cmp_out = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
        );
        assert!(!cmp_out.status.success());
    }
    let private_rows: Vec<Value> =
        serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap()).unwrap();
    assert_eq!(private_rows.len(), if reverted { 1 } else { 2 });
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    for (task, base, ours, theirs, chosen) in [
        (&id, "Held", "Local edit", "Held on peer", "Resolved held"),
        (
            &sibling,
            "Sibling",
            "Private sibling",
            "Incoming sibling",
            "Resolved sibling",
        ),
    ] {
        if reverted && task == &id {
            continue;
        }
        let row = private_rows
            .iter()
            .find(|row| row["task"] == task.as_str())
            .unwrap();
        let doc = |side: &str| serde_json::from_str::<Value>(row[side].as_str().unwrap()).unwrap();
        assert_eq!(doc("base")["title"], base);
        assert_eq!(doc("local")["title"], ours);
        let mut choice = doc("incoming");
        assert_eq!(choice["title"], theirs);
        choice["title"] = Value::from(chosen);
        let path = dir.join(format!(".engram/tasks/{task}.json"));
        let markers = fs::read_to_string(&path).unwrap();
        assert!(
            markers.contains(ours) && markers.contains(theirs),
            "{markers}"
        );
        fs::write(path, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
    }
    // Both exports can also change the project envelope. Resolve that
    // listed file just as in an ordinary private-branch text conflict.
    let envelope = ".engram/project.json";
    if fs::read_to_string(dir.join(envelope))
        .unwrap()
        .contains("<<<<<<<")
    {
        assert!(message.contains(&format!("edit={envelope}")), "{message}");
        let parent = message
            .split_whitespace()
            .find_map(|field| field.strip_prefix("local_parent="))
            .unwrap();
        assert_eq!(parent, tip);
        let bytes =
            data_worktree::git(local.checkout(), &["show", &format!("{parent}:{envelope}")]);
        fs::write(dir.join(envelope), bytes).unwrap();
    }
    assert_eq!(local.title(held), "Local edit");
    assert_eq!(sync_head(&local), tip);
    if !reverted {
        let retry = sync_cli(&local, &["sync"], &["--no-push"]);
        let report = String::from_utf8_lossy(&retry.stderr);
        assert!(!retry.status.success(), "{report}");
        assert_eq!(conflict_id_from_stderr(&report), conflict);
        let rows: Vec<Value> =
            serde_json::from_str(report.split_once("git_task_conflicts=").unwrap().1).unwrap();
        assert_eq!(rows.len(), 2, "{report}");
        for row in &rows {
            assert_eq!(row["operands_omitted"], "metadata_only", "{report}");
            assert!(
                row.get("base").is_none()
                    && row.get("local").is_none()
                    && row.get("incoming").is_none()
            );
        }
        assert!(rows.iter().any(|row| row["task"] == id.as_str()));
        assert!(rows.iter().any(|row| row["task"] == sibling.as_str()));
        assert!(
            !report.contains("Local edit")
                && !report.contains("Private sibling")
                && !report.contains("Incoming sibling"),
            "{report}"
        );
    }
    let resolved = sync_cli(
        &local,
        &["sync"],
        &["--resolve-conflict", &conflict, "--no-push"],
    );
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    assert_eq!(local.title(sibling_id), "Resolved sibling");
    let expected_title = if reverted {
        "Local edit"
    } else {
        "Resolved held"
    };
    assert_eq!(local.title(held), expected_title);
    let document = sync_task_file(&local, held);
    assert_eq!(document["title"], expected_title);
    if reverted {
        assert_eq!(
            document["prerequisites"],
            local.task_file(held)["prerequisites"]
        );
    } else {
        assert_eq!(document["prerequisites"], serde_json::json!([sibling_id.0]));
    }
    if !reverted {
        let prepared = sync_head(&local);
        assert!(sync_cli(&local, &["sync"], &["--no-push"]).status.success());
        assert_eq!(sync_head(&local), prepared);
    }
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn released_resolution_rechecks_a_choice_back_to_the_import_parent() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote, held, _) = retained_planning_hosts(fixture.path(), false);
    let independent = sync_task_id(&local, "Admitted beside the hold");
    let before = sync_head(&local);
    let id = held.0.to_string();
    local.work(&["update", &id, "--title", "Local edit"]);
    local.work(&["update", &id, "--release", "--reason", "Ready for sync"]);
    let other = independent.0.to_string();
    peer.work(&["update", &other, "--title", "Peer rename"]);
    publish_peer_edit(&peer, false, "Rename an independent task beside Held");

    let open = sync_cli(&local, &["sync"], &["--no-push"]);
    let message = String::from_utf8_lossy(&open.stderr);
    assert!(
        !open.status.success() && message.contains("--resolve-conflict"),
        "{message}"
    );
    let conflict = conflict_id_from_stderr(&message);
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    let path = format!(".engram/tasks/{other}.json");
    let staged: Value = serde_json::from_slice(&fs::read(dir.join(&path)).unwrap()).unwrap();
    assert_eq!(staged["title"], "Peer rename");
    // Accept the held peer edit, but deliberately undo the independent
    // rename. This choice leaves no delta from the actual private parent.
    let held_path = format!(".engram/tasks/{id}.json");
    fs::copy(peer.data().join(&held_path), dir.join(&held_path)).unwrap();
    let selected = sync_file(&local, &path);
    fs::write(dir.join(&path), &selected).unwrap();
    local.work(&["update", &other, "--title", "Concurrent local rename"]);
    let stale = sync_cli(
        &local,
        &["sync"],
        &["--resolve-conflict", &conflict, "--no-push"],
    );
    let error = String::from_utf8_lossy(&stale.stderr);
    assert!(
        !stale.status.success()
            && error.contains("stale conflict resolution")
            && error.contains(&other),
        "{error}"
    );
    assert_eq!(fs::read(dir.join(&path)).unwrap(), selected);
    assert_eq!(local.title(independent), "Concurrent local rename");
    assert_eq!(local.title(held), "Local edit");
    assert_eq!(sync_head(&local), before);
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn one_command_keeps_local_planning_when_peer_reverts_a_released_edit() {
    let seed_dir = test_support::temp_home().unwrap();
    let (local, peer, _remote, held, _) = retained_planning_hosts(seed_dir.path(), false);
    let id = held.0.to_string();
    local.work(&["update", &id, "--title", "Local edit"]);
    local.work(&["update", &id, "--release", "--reason", "Ready for sync"]);
    let path = format!(".engram/tasks/{id}.json");
    fs::copy(local.data().join(&path), peer.data().join(&path)).unwrap();
    peer.commit("Restore the agreed task file");
    push(&peer);
    let snapshot = test_support::DirSnapshot::capture(seed_dir.path());

    for advanced in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = restore_hosts(fixture.path(), &snapshot);
        if advanced {
            local.merge_from(&peer);
        }
        let sync = || {
            let output = sync_cli(&local, &["sync"], &["--no-push"]);
            assert!(
                output.status.success(),
                "advanced={advanced} {}",
                String::from_utf8_lossy(&output.stderr)
            );
            sync_head(&local)
        };
        let prepared = sync();
        assert_eq!(local.title(held), "Local edit");
        let document = sync_task_file(&local, held);
        assert_eq!(document["title"], "Local edit");
        assert_eq!(
            document["prerequisites"],
            local.task_file(held)["prerequisites"]
        );
        if !advanced {
            assert_eq!(sync(), prepared);
        }
        assert_eq!(remote_tip(&remote), peer.head());
    }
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

fn sync_cli_in(root: &Path, local: &Host) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
    command
        .current_dir(root)
        .env_remove("ENGRAM_HOME")
        .env_remove("ENGRAM_ACTOR_CONTEXT")
        .env_remove("ENGRAM_ACTOR_ID")
        .env_remove("ENGRAM_SESSION_ID")
        .env("TOKIO_WORKER_THREADS", "1")
        .env("ENGRAM_TEST_DISABLE_SOURCE_DEADLINE", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            local.checkout().join(".gitconfig-absent"),
        );
    command
}

fn printed_sync_args(message: &str) -> Vec<String> {
    // The formatter quotes the whole --flag=value word. These fixed
    // fixture paths have no embedded quotes, whitespace or escapes.
    printed_command(message, "engram ")
        .into_iter()
        .map(
            |arg| match arg.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                Some(value) => value.to_owned(),
                None => arg,
            },
        )
        .collect()
}

#[test]
fn one_command_resumes_text_conflict_after_checkout_ff_validation_and_remote_advance() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = confirmed_hosts(fixture.path());
    let task = sync_task_id(&local, "Shared task");
    let id = task.0.to_string();
    let path = format!(".engram/tasks/{id}.json");
    local.work(&["update", &id, "--title", "Local"]);
    peer.work(&["update", &id, "--title", "Incoming"]);
    publish_peer_edit(&peer, false, "Peer edit");
    local.merge_from(&peer);
    assert!(
        !String::from_utf8(data_worktree::git(
            local.checkout(),
            &["for-each-ref", "refs/engram/data/engram-data"]
        ))
        .unwrap()
        .contains("refs/engram/data/engram-data")
    );
    // Relative selectors remain shell-independent in the printed command.
    // No implicit home or marker is available when running it verbatim.
    let cli = || sync_cli_in(fixture.path(), &local);
    let open = |verify_cmp: bool| {
        let out = cli()
            .args([
                "--home",
                "home-local",
                "--project-file",
                "local/.engram-project",
                "sync",
                "--actor-id",
                "operator",
                "--session-id",
                "sync-operator",
                "--actor-context",
                "fixture-context",
                "--source-skill",
                "fixture-skill",
                "--origin-machine=-lab",
                "--require-full-apply",
                "--no-push",
                "--include-memories",
                "--json",
            ])
            .output()
            .unwrap();
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{message}");
        let conflict = conflict_id_from_stderr(&message);
        let dir = local.checkout().join(".engram-conflicts").join(&conflict);
        assert!(message.contains(&path), "{message}");
        let resume = printed_sync_args(&message);
        assert!(
            resume.iter().any(|arg| arg == "--home=home-local"),
            "{message}"
        );
        assert!(
            resume
                .iter()
                .any(|arg| arg == "--project-file=local/.engram-project")
        );
        for expected in [
            "--actor-id=operator",
            "--session-id=sync-operator",
            "--actor-context=fixture-context",
            "--source-skill=fixture-skill",
            "--origin-machine=-lab",
        ] {
            assert!(resume.iter().any(|arg| arg == expected), "{message}");
        }
        assert!(resume.iter().any(|arg| arg == "--no-push"));
        assert!(resume.iter().any(|arg| arg == "--require-full-apply"));
        let blocked: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(blocked["publication"], "blocked");
        assert_eq!(blocked["push_attempts"], 0);
        assert!(resume.iter().any(|arg| arg == "--include-memories"));
        let (_, details) = message.split_once("git_task_conflicts=").unwrap();
        let rows: Value = serde_json::from_str(details).unwrap();
        assert_eq!(
            rows,
            serde_json::json!([{
                "task": id,
                "operands_omitted": "metadata_only",
            }])
        );
        assert!(
            !message.contains("Shared task") && !message.contains(&peer.title(task)),
            "{message}"
        );
        if verify_cmp {
            let cmp_rel = format!("cmp-{conflict}");
            let cmp_out = cli()
                .args([
                    "--home",
                    "home-local",
                    "--project-file",
                    "local/.engram-project",
                    "sync",
                    "--actor-id",
                    "operator",
                    "--session-id",
                    "sync-operator",
                    "--actor-context",
                    "fixture-context",
                    "--source-skill",
                    "fixture-skill",
                    "--origin-machine=-lab",
                    "--no-push",
                    "--include-memories",
                    "--comparison-dir",
                    &cmp_rel,
                    "--json",
                ])
                .output()
                .unwrap();
            assert!(!cmp_out.status.success());
            let private_rows: Value = serde_json::from_slice(
                &fs::read(
                    fixture
                        .path()
                        .join(&cmp_rel)
                        .join("git_task_conflicts.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(private_rows[0]["task"], id);
            for (side, title) in [
                ("base", "Shared task"),
                ("local", "Local"),
                ("incoming", &peer.title(task)),
            ] {
                let document: Value =
                    serde_json::from_str(private_rows[0][side].as_str().unwrap()).unwrap();
                assert_eq!(document["title"], title);
            }
        } else {
            let markers = fs::read_to_string(dir.join(&path)).unwrap();
            assert!(
                markers.contains("Local") && markers.contains(&peer.title(task)),
                "{markers}"
            );
        }
        fs::write(
            dir.join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
        (conflict, dir.join(&path), resume)
    };
    let (conflict, file, args) = open(true);
    let local_tip = sync_head(&local);
    let mut choice = sync_task_file(&local, task);
    choice["title"] = "Combined".into();
    let edited = serde_json::to_vec_pretty(&choice).unwrap();
    choice["prerequisites"] = serde_json::json!([id]);
    fs::write(&file, serde_json::to_vec_pretty(&choice).unwrap()).unwrap();
    let resume = |args: &[String]| cli().args(args).output().unwrap();
    let invalid = resume(&args);
    assert!(!invalid.status.success());
    assert_eq!(sync_head(&local), local_tip);
    assert_eq!(remote_tip(&remote), peer.head());
    assert_eq!(local.title(task), "Local");
    // Choosing the original local bytes makes the resolved Git delta
    // empty, but a newer local edit still invalidates that decision.
    let original = sync_file(&local, &path);
    fs::write(&file, &original).unwrap();
    local.work(&["update", &id, "--title", "New local edit"]);
    let stale_local = resume(&args);
    let error = String::from_utf8_lossy(&stale_local.stderr);
    assert!(
        !stale_local.status.success()
            && error.contains("stale conflict resolution")
            && error.contains(&id),
        "{error}"
    );
    assert_eq!(local.title(task), "New local edit");
    assert_eq!(fs::read(&file).unwrap(), original);
    assert_eq!(sync_head(&local), local_tip);
    local.work(&["update", &id, "--title", "Local"]);
    fs::write(&file, &edited).unwrap();
    peer.work(&["update", &id, "--title", "Incoming revised"]);
    publish_peer_edit(&peer, false, "Revise before resolution");
    let stale = resume(&args);
    let error = String::from_utf8_lossy(&stale.stderr);
    assert!(
        !stale.status.success() && error.contains("stale conflict resolution"),
        "{error}"
    );
    assert_eq!(fs::read(&file).unwrap(), edited);
    assert_eq!(sync_head(&local), local_tip);
    assert_eq!(local.title(task), "Local");
    let abort = sync_cli(
        &local,
        &["sync"],
        &["--abort-conflict", &conflict, "--keep-files"],
    );
    assert!(
        abort.status.success(),
        "{}",
        String::from_utf8_lossy(&abort.stderr)
    );

    // Retrying after abort sees the confirmed local export and the
    // checkout still naming the other parent, exactly as before merge.
    assert_eq!(sync_head(&local), local_tip);
    assert_ne!(local.head(), local_tip);
    let (_, next, args) = open(false);
    // The new file has no path overlap with a removal, but it needs the
    // ID about to be retired. The rejected choice must remain editable.
    fs::remove_file(&next).unwrap();
    let extra = peer.add_ref("New dependent");
    peer.work(&["update", &extra, "--after", &id]);
    publish_peer_edit(&peer, false, "Add task requiring the conflicted task");
    let incompatible = resume(&args);
    let error = String::from_utf8_lossy(&incompatible.stderr);
    assert!(
        !incompatible.status.success()
            && error.contains("stale conflict resolution")
            && error.contains("incompatible with the resolved graph"),
        "{error}"
    );
    assert_eq!(sync_head(&local), local_tip);
    assert_eq!(local.title(task), "Local");
    assert!(!next.exists());

    // A new local child read during graph validation has no Git
    // operand. Keeping its parent makes the same advance compatible.
    let local_child = local.add_ref_under("Added during resolution", Some(&id));
    fs::copy(&file, next).unwrap();
    let mut retry = args;
    retry.retain(|flag| flag != "--require-full-apply");
    let resolved = resume(&retry);
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let receipt: Value = serde_json::from_slice(&resolved.stdout).unwrap();
    assert_eq!(receipt["pushed"], false);
    assert_eq!(receipt["publication"], "no_push");
    assert_eq!(receipt["application"], "complete");
    assert_eq!(remote_tip(&remote), peer.head());
    assert_eq!(local.title(task), "Combined");
    assert_eq!(title_ref(&local, &extra), "New dependent");
    assert_eq!(fs::read(&file).unwrap(), edited);
    run_sync(&local, &[]);
    let received = sync_cli(&peer, &["sync"], &[]);
    assert!(
        received.status.success(),
        "{}",
        String::from_utf8_lossy(&received.stderr)
    );
    let peer_receipt: Value = serde_json::from_slice(&received.stdout).unwrap();
    assert!(peer_receipt.get("held_tasks").is_none(), "{peer_receipt}");
    assert_eq!(peer.title(task), "Combined");
    assert_eq!(title_ref(&peer, &local_child), "Added during resolution");
}

#[test]
fn one_command_skips_intermediate_checkout_removal_on_migration_and_adoption() {
    for established in [false, true] {
        let fixture = test_support::temp_home().unwrap();
        let (local, peer, remote) = new_hosts(fixture.path());
        local.add_ref("Restored task");
        // Exercise both task-only fetch and the existing memory prefetch.
        let memories = established;
        publish_seed(&local, &peer, memories);
        if established {
            start_at_confirmed_head(&local);
        }
        let id = sync_task_id(&local, "Restored task");
        let path = format!(".engram/tasks/{}.json", id.0);
        peer.git(&["rm", "--", &path]);
        peer.commit("Remove task at the intermediate checkout");
        push(&peer);
        local.merge_from(&peer);
        let checkout = local.head();
        peer.git(&["restore", "--source=HEAD^", "--", &path]);
        peer.commit("Restore the original UUID at the remote tip");
        push(&peer);

        let prepared = sync_cli(&local, &["sync"], &["--no-push"]);
        assert!(
            prepared.status.success(),
            "established={established}: {}",
            String::from_utf8_lossy(&prepared.stderr)
        );
        assert_eq!(local.head(), checkout);
        assert_eq!(sync_head(&local), peer.head());
        assert_eq!(remote_tip(&remote), peer.head());
        let database = project_database_path(&local.home, &ProjectId(PROJECT.into()));
        let item = SqliteStore::open(&database)
            .unwrap()
            .get_work_item(id)
            .unwrap();
        assert_eq!(item.lifecycle, engram::WorkLifecycle::Open);
        assert_eq!(item.title, "Restored task");
        assert_eq!(
            sync_file(&local, &path),
            fs::read(peer.data().join(&path)).unwrap()
        );
        assert_eq!(run_sync(&local, &["--no-push"])["local_head"], peer.head());
    }
}

#[test]
fn one_command_rechecks_an_edit_reverting_a_clean_merge_to_incoming() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let a = local.add_ref("A");
    let b = local.add_ref("B");
    publish_seed(&local, &peer, false);
    let [first, second] = sync_task_ids(&local, ["A", "B"]);
    local.work(&["update", &a, "--title", "Local A"]);
    local.work(&["update", &b, "--title", "Local B"]);
    peer.work(&["update", &a, "--title", "Peer A"]);
    publish_peer_edit(&peer, false, "Compete only on A");
    let stopped = sync_cli(&local, &["sync"], &["--no-push"]);
    let message = String::from_utf8(stopped.stderr).unwrap();
    assert!(!stopped.status.success(), "{message}");
    let id = conflict_id_from_stderr(&message);
    let dir = local.checkout().join(".engram-conflicts").join(&id);
    let before = sync_head(&local);
    let clean = format!(".engram/tasks/{}.json", second.0);
    assert_eq!(
        fs::read(dir.join(&clean)).unwrap(),
        sync_file(&local, &clean)
    );
    let original = fs::read(peer.data().join(&clean)).unwrap();
    assert_ne!(original, sync_file(&local, &clean));
    for path in [
        format!(".engram/tasks/{}.json", first.0),
        clean.clone(),
        ".engram/project.json".to_owned(),
    ] {
        fs::copy(peer.data().join(&path), dir.join(path)).unwrap();
    }
    peer.work(&["update", &b, "--title", "New peer B"]);
    publish_peer_edit(&peer, false, "Change B while the agent is editing");
    let refused = sync_cli(&local, &["sync"], &["--no-push", "--resolve-conflict", &id]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success()
            && error.contains("stale conflict resolution")
            && error.contains(&clean),
        "{error}"
    );
    assert_eq!(fs::read(dir.join(clean)).unwrap(), original);
    assert_eq!(sync_head(&local), before);
    assert_eq!(local.title(second), "Local B");
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn ordinary_sync_reports_only_the_task_refused_for_completion_admission() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let refused = local.add_ref("Synthetic completed task");
    let local_edit = local.add_ref("Synthetic local comparison");
    local.add_ref("Synthetic incoming comparison");
    let other = local.add_ref("Unselected completion");
    complete(&local, &other, "Other summary");
    complete(&local, &refused, "Synthetic completion summary");
    publish_seed(&local, &peer, false);
    let [refused, local_id, incoming_id, other] = sync_task_ids(
        &local,
        [
            "Synthetic completed task",
            "Synthetic local comparison",
            "Synthetic incoming comparison",
            "Unselected completion",
        ],
    );
    peer.add_ref("Synthetic earlier arrival");
    publish_peer_edit(&peer, false, "Prepare a clean legacy descendant");
    let earlier = sync_task_id(&peer, "Synthetic earlier arrival");
    local.merge_from(&peer);
    local.work(&[
        "update",
        &local_edit,
        "--title",
        "Synthetic private local edit",
    ]);
    let mut completion = peer.task_file(refused);
    let previous = completion["completion"]["completed_at"].as_str().unwrap();
    let later =
        chrono::DateTime::parse_from_rfc3339(previous).unwrap() + chrono::TimeDelta::seconds(1);
    completion["completion"]["completed_at"] = later.to_rfc3339().into();
    let mut second = peer.task_file(other);
    second["completion"]["actor"]["actor_id"] = "another-actor".into();
    let mut incoming = peer.task_file(incoming_id);
    incoming["title"] = "Synthetic private incoming edit".into();
    // A relation edit participates in validation comparisons even when it is
    // one-sided and the importer can admit it.
    incoming["prerequisites"] = serde_json::json!([local_id.0]);
    for (task, document) in [
        (refused, completion),
        (incoming_id, incoming),
        (other, second),
    ] {
        fs::write(
            peer.data().join(format!(".engram/tasks/{}.json", task.0)),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();
    }
    peer.commit("Change synthetic completion metadata and independent planning");
    push(&peer);
    let remote_before = remote_tip(&remote);

    let outcome = plain_sync(&local, &[]);
    let stderr = String::from_utf8(outcome.stderr).unwrap();
    let stdout = String::from_utf8(outcome.stdout).unwrap();
    assert_eq!(outcome.status.code(), Some(1), "{stderr}");
    assert_eq!(stdout, "");
    // Both changes are one-sided. Only the reported UUID is selected.
    let (refused, other) = if stderr.contains(&refused.0.to_string()) {
        (refused, other)
    } else {
        (other, refused)
    };
    assert!(!stderr.contains(&other.0.to_string()), "{stderr}");
    let refused_id = refused.0.to_string();
    assert_eq!(stderr.matches(&refused_id).count(), 1, "{stderr}");
    let conflict_id = conflict_id_from_stderr(&stderr);
    assert!(uuid::Uuid::parse_str(&conflict_id).is_ok(), "{stderr}");
    assert_ne!(conflict_id, refused_id);
    assert!(stderr.contains("next=--resolve-conflict"), "{stderr}");
    assert!(stderr.contains("cannot apply the incoming change to completion metadata"));
    assert!(stderr.contains("stage=merge_import_admission"), "{stderr}");
    assert!(
        stderr.contains("code=unsupported_fields field=completion"),
        "{stderr}"
    );
    assert!(
        stderr.contains("candidate_application=rolled_back"),
        "{stderr}"
    );
    assert!(
        stderr.contains("candidate_publication=not_attempted"),
        "{stderr}"
    );
    assert!(
        stderr.contains("earlier_application=committed earlier_applied_tasks=1 earlier_applied_memories=0 earlier_counts_complete=true"),
        "{stderr}"
    );
    for private in [
        local_id.0.to_string().as_str(),
        incoming_id.0.to_string().as_str(),
        earlier.0.to_string().as_str(),
        "Synthetic earlier arrival",
        "Synthetic completion summary",
        "Synthetic private local edit",
        "Synthetic private incoming edit",
        "git_task_conflicts",
        ".engram-conflicts",
        "--home",
        "--project-file",
    ] {
        assert!(
            !stderr.contains(private) && !stdout.contains(private),
            "{stderr}"
        );
    }
    assert_eq!(remote_tip(&remote), remote_before);
    assert_eq!(local.title(earlier), "Synthetic earlier arrival");
    assert_eq!(local.title(incoming_id), "Synthetic incoming comparison");
    print_synthetic_completion_refusal(&stderr);

    let retry = plain_sync(&local, &[]);
    assert!(!retry.status.success());
    assert_eq!(String::from_utf8(retry.stderr).unwrap(), stderr);

    // The refused task has both originals beside the relation edit.
    let directory = fixture.path().join("private-comparisons");
    let detail = plain_sync(&local, &["--comparison-dir", directory.to_str().unwrap()]);
    assert!(!detail.status.success());
    let detail_err = String::from_utf8(detail.stderr).unwrap();
    assert_eq!(conflict_id_from_stderr(&detail_err), conflict_id);
    assert!(
        detail_err.contains(&format!("task={refused_id} stage=merge_import_admission code=unsupported_fields field=completion")),
        "{detail_err}"
    );
    assert!(!detail_err.contains(" edit="), "{detail_err}");
    assert!(
        !detail_err.contains("removal-authorization")
            && detail_err.contains("--abort-conflict")
            && detail_err.contains("--keep-files")
            && detail_err.contains("--discard-edits"),
        "{detail_err}"
    );
    let continuation = printed_sync_args(&detail_err);
    assert!(
        continuation
            .windows(2)
            .any(|pair| pair == ["--resolve-conflict", &conflict_id]),
        "{continuation:?}"
    );
    let next_directory = continuation
        .iter()
        .find_map(|arg| arg.strip_prefix("--comparison-dir="))
        .map(Path::new)
        .unwrap();
    assert_ne!(next_directory, directory.as_path());
    assert_eq!(next_directory.parent(), directory.parent());
    assert!(!next_directory.exists(), "{next_directory:?}");
    let comparisons: Vec<Value> =
        serde_json::from_slice(&fs::read(directory.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    assert!(
        comparisons
            .iter()
            .any(|row| row["task"] == incoming_id.0.to_string())
    );
    let row = comparisons
        .iter()
        .find(|row| row["task"] == refused_id)
        .unwrap();
    assert_eq!(row["base"], row["local"]);
    assert_ne!(row["local"], row["incoming"]);
    assert!(
        !comparisons
            .iter()
            .any(|row| row["task"] == other.0.to_string())
    );
    assert_eq!(remote_tip(&remote), remote_before);

    // An explicit choice cannot also authorize an unselected rewrite.
    let conflict_dir = local
        .checkout()
        .join(".engram-conflicts")
        .join(&conflict_id);
    for path in [
        format!(".engram/tasks/{refused_id}.json"),
        ".engram/project.json".into(),
    ] {
        fs::copy(peer.data().join(&path), conflict_dir.join(path)).unwrap();
    }
    let local_before = sync_head(&local);
    let seals_before = seal_ids(&local, refused);
    // The resolver sees no change for this file. Its peer would see an
    // unmarked completion replacement and refuse the published merge.
    let path = format!(".engram/tasks/{}.json", other.0);
    let original = sync_file(&local, &path);
    fs::write(conflict_dir.join(&path), &original).unwrap();
    let reverse = plain_sync(&local, &["--resolve-conflict", &conflict_id]);
    let reason = String::from_utf8(reverse.stderr).unwrap();
    assert!(!reverse.status.success(), "{reason}");
    assert!(reason.contains("no verified completion choice"), "{reason}");
    assert!(
        reason.contains(&other.0.to_string()) && reason.contains(&conflict_id),
        "{reason}"
    );
    assert_eq!(sync_head(&local), local_before);
    assert_eq!(remote_tip(&remote), remote_before);
    assert_eq!(seal_ids(&local, refused), seals_before);
    assert_eq!(fs::read(conflict_dir.join(&path)).unwrap(), original);
    assert_eq!(local.title(incoming_id), "Synthetic incoming comparison");
    let mut unrelated = peer.task_file(other);
    unrelated["completion"]["actor"]["actor_id"] = "invented-actor".into();
    fs::write(
        conflict_dir.join(format!(".engram/tasks/{}.json", other.0)),
        serde_json::to_vec_pretty(&unrelated).unwrap(),
    )
    .unwrap();
    let private_resolution = fixture.path().join("private-resolution");
    for args in [
        vec!["--resolve-conflict", &conflict_id],
        vec![
            "--resolve-conflict",
            &conflict_id,
            "--comparison-dir",
            private_resolution.to_str().unwrap(),
        ],
    ] {
        let outcome = plain_sync(&local, &args);
        let stderr = String::from_utf8(outcome.stderr).unwrap();
        assert_eq!(outcome.status.code(), Some(1), "{stderr}");
        assert_eq!(outcome.stdout.as_slice(), b"");
        assert_eq!(stderr.matches(&other.0.to_string()).count(), 1, "{stderr}");
        assert!(!stderr.contains(&refused_id), "{stderr}");
        assert_eq!(conflict_id_from_stderr(&stderr), conflict_id);
        assert!(
            stderr.contains("stage=resolution_import_admission"),
            "{stderr}"
        );
        assert!(
            stderr.contains("code=unsupported_fields field=completion"),
            "{stderr}"
        );
        assert!(
            stderr.contains("candidate_application=rolled_back"),
            "{stderr}"
        );
        assert!(
            stderr.contains("candidate_publication=not_attempted"),
            "{stderr}"
        );
        assert!(stderr.contains("next=--resolve-conflict"), "{stderr}");
        assert!(!stderr.contains("blocking claim"), "{stderr}");
        assert!(
            !stderr.contains("removal-authorization")
                && stderr.contains("original branch")
                && stderr.contains("original options")
                && stderr.contains("fresh --comparison-dir"),
            "{stderr}"
        );
        assert!(!stderr.contains("Synthetic"), "{stderr}");
        assert!(
            stderr.contains("earlier_application=committed earlier_applied_tasks=1 earlier_applied_memories=0 earlier_counts_complete=true"),
            "{stderr}"
        );
        print_synthetic_completion_refusal(&stderr);
        assert_eq!(sync_head(&local), local_before);
        assert_eq!(remote_tip(&remote), remote_before);
        assert_eq!(seal_ids(&local, refused), seals_before);
        assert!(conflict_dir.is_dir());
    }
    let cancel = stderr
        .split_once("cancel=")
        .and_then(|(_, rest)| rest.split_once(':'))
        .map(|(flag, _)| flag)
        .unwrap();
    assert_eq!(cancel, "--abort-conflict");
    assert!(stderr.contains("--keep-files"), "{stderr}");
    let aborted = plain_sync(&local, &[cancel, &conflict_id, "--keep-files"]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    let absent = plain_sync(&local, &["--resolve-conflict", &conflict_id]);
    assert!(
        !absent.status.success()
            && String::from_utf8_lossy(&absent.stderr).contains("no open sync conflict"),
        "{}",
        String::from_utf8_lossy(&absent.stderr)
    );
    assert!(conflict_dir.is_dir());
    assert_eq!(remote_tip(&remote), remote_before);
}

fn print_synthetic_completion_refusal(stderr: &str) {
    let refusal = stderr
        .lines()
        .find(|line| line.starts_with("error: sync refused task="))
        .expect("structured completion refusal on stderr");
    println!("synthetic stderr: {refusal}");
}

#[test]
fn ordinary_sync_reports_completion_refusal_on_the_receiving_store() {
    let fixture = test_support::temp_home().unwrap();
    let (receiver, sender, remote) = new_hosts(fixture.path());
    let task_ref = receiver.add_ref("Synthetic shared completion");
    let held_ref = receiver.add_ref("Synthetic running task");
    publish_seed(&receiver, &sender, false);
    for host in [&receiver, &sender] {
        start_at_confirmed_head(host);
    }
    let task = sync_task_id(&receiver, "Synthetic shared completion");
    let held = sync_task_id(&receiver, "Synthetic running task");
    let filepath = format!(".engram/tasks/{}.json", task.0);
    let held_filepath = format!(".engram/tasks/{}.json", held.0);
    for (host, actor, summary) in [
        (
            &sender,
            "synthetic-sender",
            "Synthetic sender completion summary",
        ),
        (
            &receiver,
            "synthetic-receiver",
            "Synthetic receiver completion summary",
        ),
    ] {
        let verbs = engram::verbs::AgentVerbs::new(
            project_database_path(&host.home, &ProjectId(PROJECT.into())),
            ProjectId(PROJECT.into()),
            actor.into(),
            engram::SessionId(actor.into()),
            None,
        );
        let now = chrono::Utc::now();
        verbs
            .claim(
                engram::verbs::ClaimInput {
                    work_ref: task_ref.clone(),
                    ttl_seconds: None,
                    recover: None,
                },
                now,
            )
            .unwrap();
        verbs
            .done(
                engram::DoneInput {
                    work_ref: Some(task_ref.clone()),
                    summary: Some(summary.into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
    }
    sender.work(&["update", &held_ref, "--title", "Synthetic held change"]);
    sender.work(&["update", &held_ref, "--priority", "0"]);
    run_sync(&sender, &["--no-push"]);
    let incoming_completion = sync_file(&sender, &filepath);
    let incoming_held_change = sync_file(&sender, &held_filepath);
    let receiver_seals = seal_ids(&receiver, task);
    assert_eq!(receiver_seals.len(), 1);
    assert_eq!(run_sync(&receiver, &[])["pushed"], true);
    receiver.work(&["claim", &held_ref]);
    let before = sync_head(&receiver);

    // Present a competing completion in a fast-forward without a
    // resolution decision. Strict mode must still refuse without opening
    // an editor. Ordinary retry must preserve the original comparison.
    sender.git(&["fetch", "origin", "engram-data"]);
    sender.git(&["merge", "--ff-only", "FETCH_HEAD"]);
    fs::write(sender.data().join(&filepath), incoming_completion).unwrap();
    fs::write(sender.data().join(&held_filepath), incoming_held_change).unwrap();
    sender.commit("Prepare a synthetic fast-forward with a competing completion");
    push(&sender);
    let incoming = remote_tip(&remote);
    assert_ne!(incoming, before);
    let task_id = task.0.to_string();
    // Separate the persisted strict intent from the ordinary attempts.
    let strict_root = test_support::temp_home().unwrap();
    let (strict, _, strict_remote) = restore_hosts(
        strict_root.path(),
        &test_support::DirSnapshot::capture(fixture.path()),
    );
    let attempt = |receiver: &Host, remote: &Path, options: &[&str]| {
        let result = plain_sync(receiver, options);
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(result.status.code(), Some(1), "{stderr}");
        assert_eq!(result.stdout.as_slice(), b"");
        assert_eq!(stderr.matches(&task_id).count(), 1, "{stderr}");
        assert!(
            stderr.contains("stage=fast_forward_import_admission"),
            "{stderr}"
        );
        assert!(
            stderr.contains("code=unsupported_fields field=completion"),
            "{stderr}"
        );
        assert!(
            stderr.contains("candidate_application=rolled_back"),
            "{stderr}"
        );
        assert!(
            stderr.contains("candidate_publication=not_attempted"),
            "{stderr}"
        );
        assert!(stderr.contains("cannot apply the incoming change to completion metadata"));
        assert!(stderr.contains("other_unapplied_tasks=1"), "{stderr}");
        assert!(!stderr.contains(&held.0.to_string()), "{stderr}");
        assert!(!stderr.contains("Synthetic held change"), "{stderr}");
        assert!(
            !stderr.contains("Synthetic sender completion summary"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("Synthetic receiver completion summary"),
            "{stderr}"
        );
        assert_eq!(sync_head(receiver), before);
        assert_eq!(remote_tip(remote), incoming);
        assert_eq!(seal_ids(receiver, task), receiver_seals);
        assert_eq!(receiver.title(held), "Synthetic running task");
        stderr
    };
    for options in [&["--require-full-apply", "--no-push"][..], &[]] {
        let stderr = attempt(&strict, &strict_remote, options);
        assert!(!stderr.contains("conflict_id="), "{stderr}");
        assert!(
            stderr.lines().any(|line| line.starts_with("application=")
                && line.contains("publication=")
                && line.contains("push_attempts=0")),
            "{stderr}"
        );
    }
    let initial = attempt(&receiver, &remote, &[]);
    let id = conflict_id_from_stderr(&initial);
    assert_ne!(id, task_id);
    assert!(
        initial.contains(&format!("--resolve-conflict {id}"))
            && !initial.contains("If authorized")
            && !initial.contains("removal-authorization"),
        "{initial}"
    );
    print_synthetic_completion_refusal(&initial);
    assert_eq!(initial, attempt(&receiver, &remote, &[]));
}

#[test]
fn private_replay_keeps_invalid_peer_memory_state_out_of_both_streams() {
    check_invalid_peer_memory(MemoryTransition::Replay);
}

#[test]
fn private_checkout_keeps_invalid_peer_memory_state_out_of_both_streams() {
    check_invalid_peer_memory(MemoryTransition::Migration);
    check_invalid_peer_memory(MemoryTransition::Adoption);
}

#[derive(Clone, Copy)]
enum MemoryTransition {
    Replay,
    Migration,
    Adoption,
}

fn check_invalid_peer_memory(transition: MemoryTransition) {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = memory_hosts(fixture.path());
    let reference = "refs/engram/data/engram-data";
    for host in [&local, &peer] {
        host.git(&["merge", "--ff-only", reference]);
    }
    let task = sync_task_id(&local, "Warmup task");
    match transition {
        MemoryTransition::Replay => {
            // Recreate the gap after the ref update but before SQLite commits.
            local.git(&["rm", "--", &format!(".engram/tasks/{}.json", task.0)]);
            local.commit("Remove task");
            local.git(&["update-ref", reference, "HEAD"]);
        }
        MemoryTransition::Migration => {
            // This isolated store has the confirmed import but no private ref.
            local.git(&["update-ref", "-d", reference, "HEAD"]);
        }
        MemoryTransition::Adoption => {}
    }
    let pending = local.head();
    let private_ref = || data_worktree::git(local.checkout(), &["for-each-ref", reference]);
    let before = private_ref();
    let path = peer.data().join(".engram/memories/rule/head.json");
    let mut head: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let private = "private-invalid-remote-state";
    head["head"]["state"] = private.into();
    fs::write(path, serde_json::to_vec_pretty(&head).unwrap()).unwrap();
    peer.commit("Invalid peer memory state");
    push(&peer);
    if !matches!(transition, MemoryTransition::Replay) {
        local.merge_from(&peer);
        assert_eq!(local.head(), peer.head());
    }

    let directory = fixture.path().join("private");
    let result = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", directory.to_str().unwrap()],
    );
    let report = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success()
            && report.contains(&pending)
            && report.contains(&peer.head())
            && report.contains("validation.json")
            && !report.contains(private)
            && !String::from_utf8_lossy(&result.stdout).contains(private),
        "{report}"
    );
    let detail: String =
        serde_json::from_slice(&fs::read(directory.join("validation.json")).unwrap()).unwrap();
    assert!(
        detail.contains(private) && detail.contains("invalid memory head JSON"),
        "{detail}"
    );
    assert_eq!(local.title(task), "Warmup task");
    assert_eq!(memory_body(&local, "rule"), "steady rule v1");
    assert_eq!(private_ref(), before);
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn private_sync_keeps_a_rejected_peer_value_out_of_the_first_comparison_error() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = enrolled_hosts(fixture.path());
    let task = sync_task_id(&local, "Shared task");
    let refuse = |name: &str, private: &str| {
        let directory = fixture.path().join(name);
        let result = sync_cli(
            &local,
            &["sync"],
            &["--no-push", "--comparison-dir", directory.to_str().unwrap()],
        );
        let report = String::from_utf8_lossy(&result.stderr);
        let prepared = sync_head(&local);
        assert!(
            !result.status.success()
                && report.contains(&prepared)
                && report.contains(&peer.head())
                && report.contains("validation.json")
                && !report.contains("--resolve-conflict")
                && !report.contains(private)
                && !String::from_utf8_lossy(&result.stdout).contains(private),
            "{report}"
        );
        let detail: String =
            serde_json::from_slice(&fs::read(directory.join("validation.json")).unwrap()).unwrap();
        assert!(detail.contains(private), "{detail}");
        assert_eq!(local.title(task), "Shared task");
        assert_eq!(remote_tip(&remote), peer.head());
    };
    // A fast-forward checks the project envelope before choosing an
    // importer. A subsequent divergent merge decodes the task itself.
    let seed = sync_head(&local);
    let envelope = ".engram/project.json";
    let mut invalid: Value = serde_json::from_slice(&sync_file(&peer, envelope)).unwrap();
    let private = "private-invalid-notes-flag";
    invalid["profile"]["include_notes"] = private.into();
    fs::write(
        peer.data().join(envelope),
        serde_json::to_vec_pretty(&invalid).unwrap(),
    )
    .unwrap();
    peer.commit("Malformed peer envelope");
    push(&peer);
    refuse("profile", private);
    assert_eq!(sync_head(&local), seed);
    local.merge_from(&peer);
    refuse("attached", private);
    assert_eq!(sync_head(&local), seed);
    peer.git(&["restore", "--source=HEAD^", "--", envelope]);
    peer.commit("Repair peer envelope");
    push(&peer);
    local.merge_from(&peer);
    run_sync(&local, &["--no-push"]);

    let path = format!(".engram/tasks/{}.json", task.0);
    local.add_ref("Independent local addition");
    let mut invalid = peer.task_file(task);
    let private = "private-invalid-first-lifecycle";
    invalid["lifecycle"] = private.into();
    fs::write(
        peer.data().join(&path),
        serde_json::to_vec_pretty(&invalid).unwrap(),
    )
    .unwrap();
    peer.commit("Malformed peer task");
    push(&peer);
    refuse("task", private);
    let added = sync_task_id(&local, "Independent local addition");
    peer.git(&["restore", "--source=HEAD^", "--", &path]);
    peer.commit("Repair peer task");
    push(&peer);
    run_sync(&local, &["--no-push"]);
    assert_eq!(sync_task_id(&local, "Independent local addition"), added);
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn one_command_refuses_retiring_a_clean_removal_restored_during_resolution() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = new_hosts(fixture.path());
    let edited = local.add_ref("Edited");
    local.add_ref("Retained");
    publish_seed(&local, &peer, false);
    let [task, retained] = sync_task_ids(&local, ["Edited", "Retained"]);
    let removed = format!(".engram/tasks/{}.json", retained.0);
    let path = format!(".engram/tasks/{}.json", task.0);
    local.work(&["update", &edited, "--title", "Local choice"]);
    peer.work(&["update", &edited, "--title", "Incoming choice"]);
    peer.receipt("export", &[]);
    peer.git(&["rm", "--", &removed]);
    peer.commit("Change one task and remove another");
    push(&peer);

    let stopped = sync_cli(&local, &["sync"], &["--no-push"]);
    let diagnostic = String::from_utf8(stopped.stderr).unwrap();
    assert!(!stopped.status.success(), "{diagnostic}");
    let id = conflict_id_from_stderr(&diagnostic);
    let dir = local.checkout().join(".engram-conflicts").join(&id);
    assert!(!dir.join(&removed).exists());
    let before = sync_head(&local);
    // Resolving to incoming makes incoming..candidate empty for tasks.
    for file in [path.as_str(), ".engram/project.json"] {
        fs::copy(peer.data().join(file), dir.join(file)).unwrap();
    }
    peer.git(&["restore", "--source=HEAD^", "--", &removed]);
    peer.commit("Restore task before resolution");
    push(&peer);
    let refused = sync_cli(&local, &["sync"], &["--no-push", "--resolve-conflict", &id]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success()
            && error.contains(&removed)
            && error.contains("before its local retirement"),
        "{error}"
    );
    assert_eq!(sync_head(&local), before);
    assert_eq!(local.title(task), "Local choice");
    assert_eq!(local.title(retained), "Retained");
    assert_eq!(remote_tip(&remote), peer.head());
    assert_eq!(
        fs::read(dir.join(&path)).unwrap(),
        fs::read(peer.data().join(&path)).unwrap()
    );
}

#[test]
fn one_command_reports_the_unmerged_task_stages_and_keeps_the_git_merge() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _) = confirmed_hosts(fixture.path());
    // The checkout receives an independent addition before a second
    // remote commit conflicts with local text. Migration commits the first
    // import even though the later merge cannot complete.
    peer.add_ref("Earlier arrival");
    publish_peer_edit(&peer, false, "First peer advance");
    let earlier = sync_task_id(&peer, "Earlier arrival");
    local.merge_from(&peer);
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
    assert_eq!(local.title(earlier), "Earlier arrival");
    let (applied, _) = refusal.split_once("the data merge has conflicts").unwrap();
    assert!(
        applied.contains(&legacy_head_before) && applied.contains(&format!("task {}", earlier.0)),
        "{refusal}"
    );
    assert!(!applied.contains(&format!("task {task_ref}")), "{refusal}");
    // Treat the first response as lost. The durable open conflict must
    // identify the earlier committed subset again on ordinary retry.
    // Hide the shared ancestor in the checkout without moving either tip.
    // Redisplay must still use the complete history seen at opening.
    let shallow = local.checkout().join(".git/shallow");
    assert!(!shallow.exists());
    fs::write(&shallow, format!("{peer_tip}\n")).unwrap();
    let retry = ordinary_sync_output(&local, &["--no-push"]);
    fs::remove_file(shallow).unwrap();
    let report = String::from_utf8(retry.stderr).unwrap();
    assert!(
        !retry.status.success() && report.contains("--resolve-conflict"),
        "{report}"
    );
    assert!(
        report.contains(&legacy_head_before) && report.contains(&format!("task {}", earlier.0)),
        "{report}"
    );
    assert!(!report.contains(&format!("task {task_ref}")), "{report}");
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
    assert_eq!(report.split_once("git_task_conflicts=").unwrap().1, details);
    assert_eq!(conflict_id_from_stderr(&report), conflict_id);
    assert!(!details.contains("Local  change"), "{details}");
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
            "operands_omitted": "metadata_only",
        }])
    );
    let cmp = fixture.path().join("cmp-unmerged-stages");
    let cmp_out = ordinary_sync_output(
        &local,
        &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
    );
    assert!(!cmp_out.status.success());
    let private_conflicts: Value =
        serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap()).unwrap();
    assert_eq!(
        private_conflicts,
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
fn one_command_keeps_verified_imports_across_a_second_interrupted_conflict() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = confirmed_hosts(fixture.path());
    peer.add_ref("Earlier arrival");
    peer.add_ref("Second dispute");
    publish_peer_edit(&peer, false, "Earlier arrivals");
    local.merge_from(&peer);
    let adopted = local.head();
    let [first, second, earlier] =
        sync_task_ids(&peer, ["Shared task", "Second dispute", "Earlier arrival"]);
    let edit = |id: engram::WorkId, ours: &str, theirs: &str| {
        let id = id.0.to_string();
        local.work(&["update", &id, "--title", ours]);
        peer.work(&["update", &id, "--title", theirs]);
        publish_peer_edit(&peer, false, theirs);
    };
    let stop = |out: Output| {
        let report = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && report.contains("--resolve-conflict"),
            "{report}"
        );
        assert!(report.contains(&adopted), "{report}");
        assert_eq!(
            report.matches(&format!("task {}", earlier.0)).count(),
            1,
            "{report}"
        );
        report
    };
    let choose = |conflict: &str, task: engram::WorkId| {
        let dir = local.checkout().join(".engram-conflicts").join(conflict);
        let path = format!(".engram/tasks/{}.json", task.0);
        fs::write(dir.join(&path), sync_file(&local, &path)).unwrap();
        fs::write(
            dir.join(".engram/project.json"),
            sync_file(&local, ".engram/project.json"),
        )
        .unwrap();
    };
    edit(first, "Local first", "Incoming first");
    let invoke = |args: &[String]| {
        sync_cli_in(fixture.path(), &local)
            .args(args)
            .output()
            .unwrap()
    };
    let opening = stop(invoke(
        &[
            "--home=home-local",
            "--project-file=local/.engram-project",
            "sync",
            "--actor-id=operator",
            "--session-id=sync-operator",
            "--json",
            "--no-push",
            "--comparison-dir=initial",
        ]
        .map(str::to_owned),
    ));
    let first_conflict = conflict_id_from_stderr(&opening);
    let destination = |args: &[String]| {
        fixture.path().join(
            args.iter()
                .find_map(|arg| arg.strip_prefix("--comparison-dir="))
                .unwrap(),
        )
    };
    let resume = printed_sync_args(&opening);
    let first_dir = destination(&resume);
    assert!(!first_dir.exists());
    choose(&first_conflict, first);
    let file = local
        .checkout()
        .join(".engram-conflicts")
        .join(&first_conflict)
        .join(format!(".engram/tasks/{}.json", first.0));
    let mut invalid = sync_task_file(&local, first);
    let private_value = "private-invalid-lifecycle";
    invalid["lifecycle"] = private_value.into();
    fs::write(&file, serde_json::to_vec_pretty(&invalid).unwrap()).unwrap();
    let before = sync_head(&local);
    let refused = stop(invoke(&resume));
    assert_eq!(sync_head(&local), before);
    assert!(
        !refused.contains(private_value) && refused.contains("validation.json"),
        "{refused}"
    );
    let detail: String =
        serde_json::from_slice(&fs::read(first_dir.join("validation.json")).unwrap()).unwrap();
    assert!(detail.contains(private_value), "{detail}");
    let corrected = printed_sync_args(&refused);
    let next_dir = destination(&corrected);
    assert!(!next_dir.exists());
    choose(&first_conflict, first);
    edit(second, "Local second", "Incoming second");
    let followup = stop(invoke(&corrected));
    for body in ["git_task_conflicts=", "Local second", "Incoming second"] {
        assert!(!followup.contains(body), "{followup}");
    }
    let second_conflict = conflict_id_from_stderr(&followup);
    assert_ne!(second_conflict, first_conflict);
    assert_ne!(second_conflict, second.0.to_string());
    let incoming_parent = |report: &str| {
        report
            .split_whitespace()
            .find_map(|field| field.strip_prefix("incoming_parent="))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("missing incoming_parent in {report}"))
    };
    let recorded_incoming_parent = incoming_parent(&followup);
    choose(&second_conflict, second);
    // The new opening replaced the first record before its response was
    // received. The earlier import and the original stages survive.
    let retry = stop(sync_cli(&local, &["sync"], &["--no-push"]));
    assert_eq!(conflict_id_from_stderr(&retry), second_conflict);
    assert_eq!(incoming_parent(&retry), recorded_incoming_parent);
    let details = retry.split_once("git_task_conflicts=").unwrap().1;
    let rows: Vec<Value> = serde_json::from_str(details).unwrap();
    assert_eq!(
        rows,
        vec![serde_json::json!({
            "task": second.0.to_string(),
            "operands_omitted": "metadata_only",
        })]
    );
    assert!(
        !retry.contains("Local second") && !retry.contains("Incoming second"),
        "{retry}"
    );
    let private_rows: Vec<Value> =
        serde_json::from_slice(&fs::read(next_dir.join("git_task_conflicts.json")).unwrap())
            .unwrap();
    assert_eq!(private_rows.len(), 1);
    assert_eq!(private_rows[0]["task"], rows[0]["task"]);
    assert_eq!(private_rows[0]["task"], second.0.to_string());
    let private_local: Value =
        serde_json::from_str(private_rows[0]["local"].as_str().unwrap()).unwrap();
    let private_incoming: Value =
        serde_json::from_str(private_rows[0]["incoming"].as_str().unwrap()).unwrap();
    assert_eq!(private_local["title"], "Local second");
    assert_eq!(private_incoming["title"], "Incoming second");
    let resolved = sync_cli(
        &local,
        &["sync"],
        &["--resolve-conflict", &second_conflict, "--no-push"],
    );
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let receipt: Value = serde_json::from_slice(&resolved.stdout).unwrap();
    let prior = receipt["prior_imports"].as_array().unwrap();
    let arrivals = prior
        .iter()
        .filter(|row| row["commit"] == adopted)
        .collect::<Vec<_>>();
    assert_eq!(arrivals.len(), 1, "{prior:?}");
    assert_eq!(arrivals[0]["task_count"], 2);
    assert_eq!(arrivals[0]["memory_count"], 0);
    let tasks = arrivals[0]["tasks"].as_array().unwrap();
    assert!(tasks.contains(&Value::from(earlier.0.to_string())));
    assert!(tasks.contains(&Value::from(second.0.to_string())));
    assert!(
        prior
            .iter()
            .all(|row| row["commit"] != receipt["local_head"])
    );
    assert!(
        run_sync(&local, &["--no-push"])
            .get("prior_imports")
            .is_none()
    );
    assert_eq!(local.title(first), "Local first");
    assert_eq!(local.title(second), "Local second");
    assert_eq!(local.title(earlier), "Earlier arrival");
    assert_eq!(remote_tip(&remote), peer.head());
}

#[test]
fn successful_push_reports_a_prior_memory_import_without_its_body() {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, remote) = memory_hosts(fixture.path());
    for host in [&local, &peer] {
        host.git(&["merge", "--ff-only", "refs/engram/data/engram-data"]);
    }
    let body = "Earlier private rule body";
    peer.work(&["remember", body, "--key", "earlier-rule"]);
    publish_peer_edit(&peer, true, "Independent memory");
    local.merge_from(&peer);
    let adopted = local.head();
    let task = sync_task_id(&local, "Shared task");
    let id = task.0.to_string();
    local.work(&["update", &id, "--title", "Local title"]);
    peer.work(&["update", &id, "--title", "Incoming title"]);
    publish_peer_edit(&peer, true, "Competing edit");

    let opening = sync_cli(&local, &["sync"], &[]);
    let report = String::from_utf8(opening.stderr).unwrap();
    assert!(
        !opening.status.success() && report.contains(&adopted),
        "{report}"
    );
    let conflict = conflict_id_from_stderr(&report);
    let dir = local.checkout().join(".engram-conflicts").join(&conflict);
    for path in [
        format!(".engram/tasks/{id}.json"),
        ".engram/project.json".into(),
    ] {
        fs::write(dir.join(&path), sync_file(&local, &path)).unwrap();
    }
    let result = sync_cli_in(fixture.path(), &local)
        .args([
            "--home=home-local",
            "--project-file=local/.engram-project",
            "sync",
            "--actor-id=operator",
            "--session-id=sync-operator",
            "--resolve-conflict",
            &conflict,
        ])
        .output()
        .unwrap();
    let report = String::from_utf8(result.stdout).unwrap();
    let err = String::from_utf8(result.stderr).unwrap();
    assert!(
        result.status.success() && report.contains(&adopted),
        "{report} {err}"
    );
    assert_eq!(report.matches("memory earlier-rule").count(), 1, "{report}");
    assert!(!report.contains(body) && !err.contains(body));
    assert_eq!(memory_body(&local, "earlier-rule"), body);
    assert_eq!(remote_tip(&remote), sync_head(&local));
    assert_ne!(remote_tip(&remote), peer.head());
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

// Start after a real memory-enabled push and fast-forward, ahead of the
// attached data branches.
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
        if imported {
            // A tag with the same spelling as the prepared commit names
            // the old tip. Publishing that tag would report a no-op.
            let old = remote_tip(&remote);
            assert_ne!(old, committed);
            host.git(&["update-ref", &format!("refs/tags/{committed}"), &old]);
        }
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
    assert!(
        stderr.contains("enroll this host") && !stderr.contains("--resolve-conflict"),
        "{stderr}"
    );
}

fn ordinary_sync_git_root_starts(
    host: &Host,
    trace_path: &Path,
    extra: &[&str],
) -> (Value, Vec<Vec<String>>) {
    let (output, starts) = traced_sync(host, trace_path, extra);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "traced sync {extra:?}: {stderr}");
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

pub(super) fn traced_sync(
    host: &Host,
    trace_path: &Path,
    extra: &[&str],
) -> (Output, Vec<Vec<String>>) {
    traced_sync_with(host, trace_path, extra, |_| {})
}

fn traced_sync_with(
    host: &Host,
    trace_path: &Path,
    extra: &[&str],
    configure: impl FnOnce(&mut Command),
) -> (Output, Vec<Vec<String>>) {
    let trace = engram::task_sync::git::plain_path(trace_path).unwrap();
    let _ = fs::remove_file(&trace);
    let mut cli = command(&host.home, &host.marker);
    configure(&mut cli);
    let output = cli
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
    (output, starts)
}

#[cfg(unix)]
#[test]
fn strict_sync_uses_configured_scp_ssh_for_observation_and_retry() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote, held, sibling) = retained_planning_hosts(root, true);
    let incoming = peer.add_ref("Fetch through SSH");
    publish_peer_edit(&peer, true, "Advance peer beside hold");
    let before = remote_tip(&remote);
    let destination = "git@sync.invalid:team/data.git";
    local.git(&["remote", "set-url", "origin", destination]);
    local.work(&[
        "update",
        &sibling.0.to_string(),
        "--title",
        "Independent edit",
    ]);

    // Only the CLI child sees this SSH stand-in. Accept exactly the configured
    // destination and run the corresponding Git service on the fixture.
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
set -eu
test "$1" = -o && test "$2" = BatchMode=yes || exit 2
shift 2
if test "$1" = -o && test "$2" = SendEnv=GIT_PROTOCOL; then shift 2; fi
test "$#" = 2 && test "$1" = git@sync.invalid || exit 3
case "$2" in
    "git-upload-pack 'team/data.git'") service=upload-pack ;;
    "git-receive-pack 'team/data.git'") service=receive-pack ;;
    *) exit 4 ;;
esac
echo "$service" >> "$TEST_SSH_LOG"
if test "$TEST_SSH_REFUSE" = yes; then
    echo private-transport-detail >&2
    exit 5
fi
exec git "$service" "$TEST_SSH_BARE"
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let log = root.join("ssh.log");
    let attempt = |flags: &[&str], expected: usize, refuse: bool| {
        fs::write(&log, "").unwrap();
        let (output, commands) = traced_sync_with(&local, &root.join("ssh.jsonl"), flags, |cli| {
            cli.env("PATH", &path)
                .env("GIT_SSH_VARIANT", "ssh")
                .env("TEST_SSH_REFUSE", if refuse { "yes" } else { "no" })
                .env("TEST_SSH_LOG", &log)
                .env("TEST_SSH_BARE", &remote);
        });
        let pushes = commands
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "push"))
            .count();
        assert_eq!(pushes, expected, "{output:?}");
        let receipt: Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(receipt["push_attempts"], expected as u64);
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().filter(|call| *call == "receive-pack").count(),
            expected
        );
        (output, receipt, calls)
    };
    let (output, partial, calls) = attempt(&["--require-full-apply"], 0, false);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(calls.lines().any(|call| call == "upload-pack"));
    assert_eq!(partial["application"], "partial");
    assert_eq!(partial["publication"], "blocked");
    assert_eq!(partial["pushed"], false);
    assert_eq!(title_ref(&local, &incoming), "Fetch through SSH");
    assert_eq!(partial["held_tasks"][0]["task"], held.0.to_string());
    assert_eq!(remote_tip(&remote), before);

    local.work(&[
        "update",
        &held.0.to_string(),
        "--release",
        "--reason",
        "Finished",
    ]);
    local.git(&[
        "remote",
        "set-url",
        "origin",
        "git@sync.invalid:other/data.git",
    ]);
    let (changed, refused, calls) = attempt(&[], 0, false);
    assert_eq!(changed.status.code(), Some(1), "{changed:?}");
    let error = String::from_utf8_lossy(&changed.stderr);
    assert!(error.contains("destination changed"), "{error}");
    assert!(!error.contains("sync.invalid"));
    assert_eq!(refused["publication"], "blocked");
    assert_eq!(calls, "");
    assert_eq!(remote_tip(&remote), before);

    local.git(&["remote", "set-url", "origin", destination]);
    let (offline, blocked, calls) = attempt(&[], 0, true);
    assert_eq!(offline.status.code(), Some(1), "{offline:?}");
    assert!(calls.lines().any(|call| call == "upload-pack"));
    let error = String::from_utf8_lossy(&offline.stderr);
    assert!(
        error.contains("ls-remote") && error.contains("SSH"),
        "{error}"
    );
    assert!(!error.contains("sync.invalid") && !error.contains("private-transport-detail"));
    assert_eq!(blocked["application"], "unknown");
    assert_eq!(blocked["publication"], "blocked");
    assert_eq!(blocked["pushed"], false);
    assert_eq!(remote_tip(&remote), before);

    let (retry, published, calls) = attempt(&[], 1, false);
    assert!(retry.status.success(), "{retry:?}");
    assert!(calls.lines().any(|call| call == "upload-pack"));
    assert_eq!(published["application"], "complete");
    assert_eq!(published["publication"], "pushed");
    assert_eq!(published["pushed"], true);
    assert_ne!(remote_tip(&remote), before);
    assert_eq!(published["local_head"], remote_tip(&remote));
    assert_eq!(published["remote_head"], published["local_head"]);
}

#[test]
fn strict_sync_blocks_partial_push_and_retains_guard_through_flagless_prepare() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let (local, peer, remote, held, sibling) = retained_planning_hosts(root, true);
    let before = remote_tip(&remote);
    local.work(&[
        "update",
        &sibling.0.to_string(),
        "--title",
        "Independent edit",
    ]);
    local.work(&["remember", "Independent memory", "--key", "independent"]);
    let attempt = |flags: &[&str], expected: usize| {
        let (output, commands) = traced_sync(&local, &root.join("strict.jsonl"), flags);
        let pushes = commands
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "push"))
            .count();
        assert_eq!(pushes, expected, "{output:?}");
        let receipt: Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(receipt["push_attempts"], expected as u64);
        (output, receipt)
    };
    let (output, partial) = attempt(&["--require-full-apply"], 0);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(partial["application"], "partial");
    assert_eq!(partial["publication"], "blocked");
    assert_eq!(partial["held_tasks"][0]["task"], held.0.to_string());
    assert_ne!(sync_head(&local), before);
    assert_eq!(remote_tip(&remote), before);
    let (retry, blocked) = attempt(&[], 0);
    assert!(!retry.status.success());
    assert_eq!(blocked["publication"], "blocked");
    assert_eq!(remote_tip(&remote), before);

    local.work(&[
        "update",
        &held.0.to_string(),
        "--release",
        "--reason",
        "Finished",
    ]);
    let (output, prepared) = attempt(&["--no-push"], 0);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(prepared["application"], "complete");
    assert_eq!(prepared["publication"], "no_push");
    assert_eq!(remote_tip(&remote), before);
    local.git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        peer.checkout().to_str().unwrap(),
    ]);
    let (moved, refused) = attempt(&[], 0);
    assert!(!moved.status.success());
    assert_eq!(refused["publication"], "blocked");
    assert_eq!(remote_tip(&remote), before);
    local.git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        remote.to_str().unwrap(),
    ]);
    // A legal local branch shadows a bare OID in a push refspec. Retry
    // must publish the exact prepared commit even with this branch present.
    let candidate = prepared["local_head"].as_str().unwrap();
    assert_ne!(candidate, before);
    let shadow = format!("refs/heads/{candidate}");
    local.git(&["update-ref", &shadow, &before]);
    let (output, published) = attempt(&[], 1);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(published["publication"], "pushed");
    assert_eq!(published["local_head"], candidate);
    assert_eq!(published["remote_head"], candidate);
    assert_eq!(remote_tip(&remote), candidate);
    assert_eq!(local.title(held), "Held on peer");
    run_sync(&peer, &[]);
    assert_eq!(peer.title(sibling), "Independent edit");
    assert_eq!(memory_body(&peer, "independent"), "Independent memory");
    let (_, equal) = attempt(&["--require-full-apply"], 0);
    assert_eq!(equal["publication"], "already_equal");
    assert_eq!(equal["local_head"], equal["remote_head"]);
    let ordinary = ordinary_sync_output(&local, &[]);
    assert!(ordinary.status.success(), "{ordinary:?}");
    let receipt: Value = serde_json::from_slice(&ordinary.stdout).unwrap();
    assert!(receipt.get("publication").is_none());

    // This key is accepted locally but cannot be represented in a
    // portable folder. No task is held or withheld. The independent edit
    // makes this an actual publication opportunity on both invocations.
    let before = remote_tip(&remote);
    local.work(&["remember", "Local only", "--key", "con.txt"]);
    local.work(&[
        "update",
        &sibling.0.to_string(),
        "--title",
        "Ready to publish",
    ]);
    for flags in [&["--require-full-apply"][..], &[]] {
        let (output, partial) = attempt(flags, 0);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(partial["application"], "partial");
        assert_eq!(partial["publication"], "blocked");
        assert_eq!(partial["pushed"], false);
        assert!(partial.get("held_tasks").is_none());
        assert!(partial.get("withheld_tasks").is_none());
        assert_eq!(partial["withheld_memories"][0]["key"], "con.txt");
        assert_ne!(sync_head(&local), before);
        assert_eq!(sync_task_file(&local, sibling)["title"], "Ready to publish");
        assert_eq!(remote_tip(&remote), before);
    }
}

#[test]
fn ordinary_sync_mixed_decision_and_legacy_conflict_emits_metadata_only_inline_and_exact_comparison_dir()
 {
    let fixture = test_support::temp_home().unwrap();
    let (local, peer, _remote) = new_hosts(fixture.path());
    let dec_ref = local.add_ref("Decision task");
    let legacy_ref = local.add_ref("Legacy task");
    publish_seed(&local, &peer, false);
    let [dec_id, legacy_id] = sync_task_ids(&local, ["Decision task", "Legacy task"]);

    // Local records a portable planning decision on dec_id and edits both tasks;
    // peer edits both tasks independently (creating a mixed decision-bearing + legacy conflict).
    let decision_secret = "MIXED_DECISION_SENTINEL_BODY_DO_NOT_ECHO";
    let local_dec_title = "LOCAL_DECISION_TITLE_SENTINEL";
    let peer_dec_title = "PEER_DECISION_TITLE_SENTINEL";
    let local_legacy_title = "LOCAL_LEGACY_TITLE_SENTINEL";
    let peer_legacy_title = "PEER_LEGACY_TITLE_SENTINEL";
    local.work(&["note", &dec_ref, decision_secret, "--decision"]);
    local.work(&["update", &dec_ref, "--title", local_dec_title]);
    local.work(&["update", &legacy_ref, "--title", local_legacy_title]);
    peer.work(&["update", &dec_ref, "--title", peer_dec_title]);
    peer.work(&["update", &legacy_ref, "--title", peer_legacy_title]);
    publish_peer_edit(&peer, false, "Peer competing mixed edits");

    // 1. Plain ordinary sync (and retry) emits metadata-only on both stdout and stderr.
    for attempt in 0..2 {
        let out = sync_cli(&local, &["sync"], &["--no-push"]);
        assert!(!out.status.success(), "attempt {attempt}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        for forbidden in [
            decision_secret,
            local_dec_title,
            peer_dec_title,
            local_legacy_title,
            peer_legacy_title,
        ] {
            assert!(
                !stdout.contains(forbidden) && !stderr.contains(forbidden),
                "attempt {attempt} leaked {forbidden}: stdout={stdout} stderr={stderr}"
            );
        }
        let (_, details) = stderr.split_once("git_task_conflicts=").unwrap();
        let rows: Vec<Value> = serde_json::from_str(details).unwrap();
        assert_eq!(rows.len(), 2, "{stderr}");
        for expected_id in [dec_id.0.to_string(), legacy_id.0.to_string()] {
            let row = rows.iter().find(|r| r["task"] == expected_id).unwrap();
            assert_eq!(row["operands_omitted"], "metadata_only");
            assert!(
                row.get("base").is_none()
                    && row.get("local").is_none()
                    && row.get("incoming").is_none()
            );
        }
    }

    // 2. Explicit --comparison-dir writes exact operands (including decision body and legacy titles).
    let cmp = fixture.path().join("mixed-exact-comparison");
    let cmp_out = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
    );
    assert!(!cmp_out.status.success());
    let cmp_stderr = String::from_utf8_lossy(&cmp_out.stderr);
    assert!(
        !cmp_stderr.contains(decision_secret) && !cmp_stderr.contains(local_legacy_title),
        "{cmp_stderr}"
    );
    let private_rows: Vec<Value> =
        serde_json::from_slice(&fs::read(cmp.join("git_task_conflicts.json")).unwrap()).unwrap();
    assert_eq!(private_rows.len(), 2);
    let dec_row = private_rows
        .iter()
        .find(|r| r["task"] == dec_id.0.to_string())
        .unwrap();
    let dec_local: Value = serde_json::from_str(dec_row["local"].as_str().unwrap()).unwrap();
    assert_eq!(dec_local["title"], local_dec_title);
    assert_eq!(dec_local["decisions"][0]["body"], decision_secret);
    // The isolated conflict worktree file also retains the exact local decision operand.
    let conflict = conflict_id_from_stderr(&cmp_stderr);
    let conflict_worktree = local.checkout().join(".engram-conflicts").join(&conflict);
    let conflict_file =
        fs::read_to_string(conflict_worktree.join(format!(".engram/tasks/{}.json", dec_id.0)))
            .unwrap();
    assert!(
        conflict_file.contains(decision_secret),
        "isolated conflict worktree file must retain exact operands for resolution"
    );
    let legacy_row = private_rows
        .iter()
        .find(|r| r["task"] == legacy_id.0.to_string())
        .unwrap();
    let legacy_local: Value = serde_json::from_str(legacy_row["local"].as_str().unwrap()).unwrap();
    let legacy_incoming: Value =
        serde_json::from_str(legacy_row["incoming"].as_str().unwrap()).unwrap();
    assert_eq!(legacy_local["title"], local_legacy_title);
    assert_eq!(legacy_incoming["title"], peer_legacy_title);

    // 3. Failed --comparison-dir (existing directory) refuses with ZERO inline fallback.
    let bad_cmp_out = sync_cli(
        &local,
        &["sync"],
        &["--no-push", "--comparison-dir", cmp.to_str().unwrap()],
    );
    assert!(!bad_cmp_out.status.success());
    let bad_stdout = String::from_utf8_lossy(&bad_cmp_out.stdout);
    let bad_stderr = String::from_utf8_lossy(&bad_cmp_out.stderr);
    for forbidden in [
        decision_secret,
        local_dec_title,
        peer_dec_title,
        local_legacy_title,
        peer_legacy_title,
    ] {
        assert!(
            !bad_stdout.contains(forbidden) && !bad_stderr.contains(forbidden),
            "failed --comparison-dir must never fall back to inline operands ({forbidden}): {bad_stderr}"
        );
    }
}

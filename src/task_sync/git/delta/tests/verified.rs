//! The verified delta opens only changed blobs and derives the incoming root
//! from the recorded one.

use super::*;
use crate::task_sync::inventory::InventoryRoot;
use std::{io::Write, process::Stdio};

#[test]
fn resolution_replay_reserves_stage_bytes_before_reading_automatic_tasks() {
    let fixture = Fixture::new(2);
    let commit = fixture.commit();
    let [stage_id, automatic_id] = [fixture.tree.tasks[0].id, fixture.tree.tasks[1].id];
    let stage_path = Fixture::relative(stage_id);
    let blob = fixture.text(&["rev-parse", &format!("{commit}:{stage_path}")]);
    let stage_bytes: usize = fixture.text(&["cat-file", "-s", &blob]).parse().unwrap();
    let automatic_bytes: usize = fixture
        .text(&[
            "cat-file",
            "-s",
            &format!("{commit}:{}", Fixture::relative(automatic_id)),
        ])
        .parse()
        .unwrap();
    let tree = fixture.text(&["rev-parse", &format!("{commit}^{{tree}}")]);
    let output = format!(
        "{tree}{nul}100644 {blob} 1\t{stage_path}{nul}{nul}",
        nul = '\0'
    );
    let stage_ids = BTreeSet::from([stage_id]);
    let absent = WorkId::new();
    let automatic_ids = BTreeSet::from([automatic_id, absent]);
    let read = |limit| {
        super::super::verified::read_resolution_merge_tasks_with_budget(
            &fixture.root,
            &fixture.tree.project,
            output.as_bytes(),
            &stage_ids,
            &automatic_ids,
            limit,
        )
        .unwrap()
    };
    let _deadlines = crate::task_sync::exchange::test_support::DisableWallClockDeadlines::enter();
    let exact = read(stage_bytes + automatic_bytes);
    assert!(exact.automatic[&automatic_id].is_some());
    let limited = read(stage_bytes + automatic_bytes - 1);
    assert!(limited.stages.contains_key(&stage_id));
    assert!(!limited.automatic.contains_key(&automatic_id));
    assert!(limited.automatic[&absent].is_none());
}

fn root(tasks: &[TaskDocument]) -> InventoryRoot {
    tasks
        .iter()
        .try_fold(InventoryRoot::ZERO, InventoryRoot::including)
        .unwrap()
}

fn verified(
    fixture: &Fixture,
    base: &str,
    base_root: InventoryRoot,
    incoming: &str,
) -> Result<VerifiedTaskDelta> {
    read_verified_task_delta(
        &fixture.root,
        &fixture.tree.project.project_id,
        base,
        base_root,
        incoming,
        std::time::Duration::MAX,
    )
}

#[test]
fn a_verified_delta_reads_old_and_new_changed_blobs_only_and_derives_the_incoming_root() {
    let fixture = Fixture::new(7);
    let base_root = root(&fixture.tree.tasks);
    let base = fixture.commit();
    let mut tasks = fixture.tree.tasks.clone();
    for task in tasks.iter_mut().take(5) {
        task.title = "Changed planning text".into();
        fixture.write(task);
    }
    let removed = tasks.remove(5);
    fs::remove_file(fixture.root.join(Fixture::relative(removed.id))).unwrap();
    let added = task();
    fixture.write(&added);
    tasks.push(added.clone());
    let incoming = fixture.commit();
    reads();
    let delta = verified(&fixture, &base, base_root, &incoming).unwrap();
    let opened = task_reads();
    // Five edits read old and new, the removal its old blob, the addition its new one.
    assert_eq!(opened.len(), 12, "{opened:?}");
    assert!(!opened.contains(&Fixture::relative(fixture.tree.tasks[6].id)));
    assert_eq!(delta.changed.len(), 7);
    assert_eq!(delta.root, root(&tasks));
    delta.require_root(root(&tasks)).unwrap();
    assert_eq!(
        delta.changed[&removed.id],
        ChangedTask {
            before: Some(removed.clone()),
            after: None
        }
    );
    assert_eq!(
        delta.changed[&added.id],
        ChangedTask {
            before: None,
            after: Some(added)
        }
    );
    let error = delta.require_root(base_root).unwrap_err();
    assert_eq!(code(&error), "task_sync_inventory_root_mismatch");
    // The same commit is an empty delta with the recorded root.
    reads();
    let same = verified(&fixture, &incoming, delta.root, &incoming).unwrap();
    assert!(same.changed.is_empty());
    assert_eq!(same.root, delta.root);
    assert_eq!(task_reads(), Vec::<String>::new());
}

#[test]
fn ordinary_delta_counts_committed_metadata_bytes_with_a_crlf_checkout() {
    let fixture = Fixture::new(1);
    let folder = fixture.root.join(".engram");
    fs::write(folder.join(".gitignore"), "# first line\n# second line\n").unwrap();
    fs::write(
        folder.join(".gitattributes"),
        "project.json text eol=crlf\n.gitignore text eol=crlf\n.gitattributes text eol=crlf\n",
    )
    .unwrap();
    let base = fixture.commit();
    let mut changed = fixture.tree.tasks[0].clone();
    changed.title = "Peer edit".into();
    fixture.write(&changed);
    let incoming = fixture.commit();

    let mut committed_bytes = 0;
    for path in [
        ".engram/project.json",
        ".engram/.gitignore",
        ".engram/.gitattributes",
    ] {
        let raw = fixture.git(&["show", &format!("{incoming}:{path}")]);
        let checkout = fixture.root.join(path);
        fs::remove_file(&checkout).unwrap();
        fixture.git(&["checkout", "--", path]);
        let raw_size = u64::try_from(raw.len()).unwrap();
        assert!(fs::metadata(checkout).unwrap().len() > raw_size, "{path}");
        committed_bytes += raw_size;
    }
    assert_eq!(fixture.git(&["status", "--porcelain"]), [] as [u8; 0]);
    let actual = crate::task_sync::git::read_folder_task_delta(
        &fixture.root,
        &fixture.tree.project.project_id,
        &base,
        root(&fixture.tree.tasks),
        &incoming,
        crate::task_sync::git::FolderTaskSelection {
            held: None,
            resolutions: None,
            include_memories: false,
            read_memories: false,
        },
        Duration::MAX,
    )
    .unwrap();
    assert_eq!(actual.metadata_bytes, committed_bytes);
    assert_eq!(actual.delta.changed[&changed.id].after, Some(changed));
}

#[test]
fn a_delta_whose_path_listing_outgrows_a_general_query_is_read_whole() {
    let fixture = Fixture::new(0);
    let base = fixture.commit();
    // Store the documents in one Git pack without checking out thousands of files.
    let tasks: Vec<_> = (0..8_500).map(|_| task()).collect();
    let mut input = Vec::new();
    writeln!(
        input,
        "commit refs/heads/large-delta\ncommitter Fixture <fixture@example.invalid> 0 +0000\ndata 5\ntasks\nfrom {base}"
    )
    .unwrap();
    for task in &tasks {
        let bytes = task_sync::pretty(task).unwrap();
        writeln!(input, "M 100644 inline {}", Fixture::relative(task.id)).unwrap();
        writeln!(input, "data {}", bytes.len()).unwrap();
        input.extend_from_slice(&bytes);
        input.push(b'\n');
    }
    input.extend_from_slice(b"\ndone\n");
    let mut child = fixture
        .git_command(&["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child.stdin.take().unwrap().write_all(&input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    written.unwrap();
    let incoming = fixture.text(&["rev-parse", "refs/heads/large-delta"]);
    let listing = fixture.git(&[
        "diff-tree",
        "-r",
        "--raw",
        "-z",
        "--no-abbrev",
        &base,
        &incoming,
        "--",
        ".engram",
    ]);
    assert!(listing.len() > 1024 * 1024);
    let delta = verified(&fixture, &base, InventoryRoot::ZERO, &incoming).unwrap();
    assert_eq!(delta.changed.len(), tasks.len());
    assert_eq!(delta.root, root(&tasks));
}

#[test]
fn selected_reads_of_more_tasks_than_one_command_line_holds_return_every_document() {
    let fixture = Fixture::new(0);
    // Keep real documents throughout the batched path list, including its final entry.
    let mut expected: BTreeMap<_, _> = (0..1_200).map(|_| (WorkId::new(), None)).collect();
    let last = expected.len() - 1;
    for (index, (id, slot)) in expected.iter_mut().enumerate() {
        if index % 100 == 0 || index == last {
            let mut document = task();
            document.id = *id;
            fixture.write(&document);
            *slot = Some(document);
        }
    }
    let commit = fixture.commit();
    let read = read_tasks_at(
        &fixture.root,
        &fixture.tree.project.project_id,
        &commit,
        expected.keys().copied(),
        std::time::Duration::MAX,
    )
    .unwrap();
    assert_eq!(read, expected);
}

#[test]
fn a_shallow_clone_cannot_prove_descent_and_names_the_unshallow_remedy() {
    let fixture = Fixture::new(2);
    let first = fixture.commit();
    let mut edited = fixture.tree.tasks[0].clone();
    edited.title = "Edited after the first commit".into();
    fixture.write(&edited);
    let second = fixture.commit();
    // Both commits are branch tips of a depth-one clone: present, but with
    // the history between them cut, so descent cannot be proved there.
    fixture.git(&["branch", "earlier", &first]);
    let shallow = shallow_clone(&fixture);
    let error = read_verified_task_delta(
        &shallow,
        &fixture.tree.project.project_id,
        &first,
        root(&fixture.tree.tasks),
        &second,
        std::time::Duration::MAX,
    )
    .unwrap_err();
    assert_eq!(
        code(&error),
        "task_sync_source_history_unavailable",
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("--unshallow"), "{error:#}");
    // The complete history proves the same pair.
    verified(&fixture, &first, root(&fixture.tree.tasks), &second).unwrap();
}

#[test]
fn a_missing_recorded_commit_names_the_saved_basis_recovery_for_the_selected_profile() {
    use crate::task_sync::git::{FolderTaskSelection, read_folder_task_delta};

    let fixture = Fixture::new(2);
    let first = fixture.commit();
    let mut edited = fixture.tree.tasks[0].clone();
    edited.title = "Changed beyond the shallow boundary".into();
    fixture.write(&edited);
    let second = fixture.commit();
    let shallow = shallow_clone(&fixture);

    for include_memories in [false, true] {
        let result = read_folder_task_delta(
            &shallow,
            &fixture.tree.project.project_id,
            &first,
            root(&fixture.tree.tasks),
            &second,
            FolderTaskSelection {
                held: None,
                resolutions: None,
                include_memories,
                read_memories: include_memories,
            },
            std::time::Duration::MAX,
        );
        let error = result.err().expect("the recorded commit is missing");
        assert_eq!(code(&error), "task_sync_incremental_basis_unavailable");
        let message = format!("{error:#}");
        assert!(message.contains(&first), "{message}");
        assert!(
            message.contains(
                "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json"
            ),
            "{message}"
        );
        assert_eq!(message.contains("--include-memories"), include_memories);
    }
}

fn shallow_clone(fixture: &Fixture) -> std::path::PathBuf {
    let home = fixture.root.parent().unwrap();
    let shallow = home.join("shallow-clone");
    // A plain Git process: the hardened command forbids every transport, and
    // a shallow clone needs the file transport.
    let clone = std::process::Command::new("git")
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("global.config"))
        .env_remove("GIT_ALLOW_PROTOCOL")
        .args([
            "-c",
            "protocol.file.allow=always",
            "clone",
            "--quiet",
            "--no-local",
            "--depth",
            "1",
            "--no-single-branch",
        ])
        .arg(&fixture.root)
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    shallow
}

#[test]
fn a_commit_with_an_entry_the_format_does_not_define_refuses_like_a_complete_read() {
    let fixture = Fixture::new(2);
    let base = fixture.commit();
    let undefined = fixture.root.join(".engram/memories");
    fs::create_dir_all(&undefined).unwrap();
    fs::write(undefined.join("note.json"), "{\"body\": \"shared\"}\n").unwrap();
    let mut edited = fixture.tree.tasks[0].clone();
    edited.title = "Edited beside an undefined entry".into();
    fixture.write(&edited);
    let incoming = fixture.commit();
    // The delta and the complete snapshot admit the same folder layout, so a
    // delta never accepts what the named rebuild would then refuse.
    assert!(verified(&fixture, &base, root(&fixture.tree.tasks), &incoming).is_err());
    let _no_wall_clock_deadlines =
        crate::task_sync::exchange::test_support::DisableWallClockDeadlines::enter();
    assert!(
        crate::task_sync::git::read_task_snapshot(
            &fixture.root,
            &fixture.tree.project.project_id,
            &incoming
        )
        .is_err()
    );
}

#[test]
fn a_changed_policy_file_keeps_the_per_file_limit_and_its_removal_is_read_no_further() {
    let fixture = Fixture::new(2);
    let base_root = root(&fixture.tree.tasks);
    let base = fixture.commit();
    // A policy file one byte over the per-file limit the complete reader
    // applies: the delta refuses it by the same limit.
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let oversized = format!("#{}", "a".repeat(limit));
    fs::write(fixture.root.join(".engram/.gitignore"), oversized).unwrap();
    let grown = fixture.commit();
    let error = verified(&fixture, &base, base_root, &grown).unwrap_err();
    assert_eq!(
        code(&error),
        "task_sync_destination_file_limit",
        "{error:#}"
    );
    // Its removal reads no blob of it and is admitted.
    fs::remove_file(fixture.root.join(".engram/.gitignore")).unwrap();
    let removed = fixture.commit();
    reads();
    let delta = verified(&fixture, &grown, base_root, &removed).unwrap();
    assert_eq!(task_reads(), Vec::<String>::new());
    assert!(delta.changed.is_empty());
    assert_eq!(delta.root, base_root);
}

#[test]
fn a_force_moved_branch_refuses_even_when_its_contents_match() {
    let fixture = Fixture::new(2);
    let first = fixture.commit();
    let mut edited = fixture.tree.tasks[0].clone();
    edited.title = "Published edit".into();
    fixture.write(&edited);
    let published = fixture.commit();
    // The branch is moved back and the same content committed again: a
    // different commit that does not descend from the published one. Its
    // own message keeps it distinct even within the same second, when the
    // same parent, tree and message would give Git the identical commit.
    fixture.git(&["reset", "--hard", &first]);
    fixture.write(&edited);
    fixture.git(&["add", "--all"]);
    fixture.git(&["commit", "-m", "Rewrite the published edit"]);
    let rewritten = fixture.text(&["rev-parse", "HEAD"]);
    assert_ne!(rewritten, published);
    let mut tasks = fixture.tree.tasks.clone();
    tasks[0] = edited;
    let error = verified(&fixture, &published, root(&tasks), &rewritten).unwrap_err();
    assert_eq!(
        code(&error),
        "task_sync_source_history_diverged",
        "{error:#}"
    );
    // Forward from the shared ancestor is fine.
    verified(&fixture, &first, root(&fixture.tree.tasks), &rewritten)
        .unwrap()
        .require_root(root(&tasks))
        .unwrap();
}

#[test]
fn combined_delta_refuses_oversized_memory_blob_before_reading_its_body() {
    let fixture = Fixture::new(2);
    let base_root = root(&fixture.tree.tasks);
    let base = fixture.commit();
    let limit = usize::try_from(crate::task_sync::directory::MAX_FILE_BYTES).unwrap();
    let memory_dir = fixture.root.join(".engram/memories/oversized");
    fs::create_dir_all(&memory_dir).unwrap();
    fs::write(memory_dir.join("head.json"), "x".repeat(limit + 1)).unwrap();
    let incoming = fixture.commit();

    let _ = reads();
    let error = crate::task_sync::git::read_folder_task_delta(
        &fixture.root,
        &fixture.tree.project.project_id,
        &base,
        base_root,
        &incoming,
        crate::task_sync::git::FolderTaskSelection {
            held: None,
            resolutions: None,
            include_memories: true,
            read_memories: true,
        },
        Duration::MAX,
    )
    .err()
    .expect("oversized memory blob must refuse");
    assert!(
        format!("{error:#}").contains("exceeds the per-file limit"),
        "{error:#}"
    );
    // Refused during the recursive tree listing before cat-file opens any body.
    assert_eq!(reads(), Vec::<String>::new());
}

#[test]
fn folder_delta_enforces_independent_group_bounds_without_cross_group_borrowing() {
    let fixture = Fixture::new(3);
    let base_root = root(&fixture.tree.tasks);
    let base = fixture.commit();
    // Adding a single task produces only one changed body (after), which fits
    // within `group_limit`. Two held tasks exceed the held group's own bound
    // even though the aggregate stream budget sums multiple groups.
    let mut added = fixture.tree.tasks[0].clone();
    added.id = WorkId(uuid::Uuid::new_v4());
    added.title = "Added task".into();
    fixture.write(&added);
    let added_commit = fixture.commit();

    let one_doc_bytes = crate::task_sync::pretty(&fixture.tree.tasks[1])
        .unwrap()
        .len();
    let group_limit = one_doc_bytes + 64;
    let held_two = BTreeSet::from([fixture.tree.tasks[1].id, fixture.tree.tasks[2].id]);
    let held_error = super::super::verified::with_selection_group_limit(group_limit, || {
        crate::task_sync::git::read_folder_task_delta(
            &fixture.root,
            &fixture.tree.project.project_id,
            &base,
            base_root,
            &added_commit,
            crate::task_sync::git::FolderTaskSelection {
                held: Some(&held_two),
                resolutions: None,
                include_memories: false,
                read_memories: false,
            },
            Duration::MAX,
        )
    })
    .err()
    .expect("held group bound must refuse cross-group budget borrowing");
    assert_eq!(
        code(&held_error),
        "task_sync_destination_tree_limit",
        "{held_error:#}"
    );
    assert!(
        format!("{held_error:#}").contains("held or resolved task files"),
        "{held_error:#}"
    );

    // Mirror case on a fresh base-only fixture: modifying one task produces
    // exactly two changed bodies (before + after), exceeding the changed
    // group's own bound while the single held task leaves unused headroom.
    let edited_fixture = Fixture::new(3);
    let edited_base_root = root(&edited_fixture.tree.tasks);
    let edited_base = edited_fixture.commit();
    let mut edited = edited_fixture.tree.tasks[0].clone();
    edited.title = "Edited task".into();
    edited_fixture.write(&edited);
    let edited_commit = edited_fixture.commit();
    let held_one = BTreeSet::from([edited_fixture.tree.tasks[1].id]);
    let changed_error = super::super::verified::with_selection_group_limit(group_limit, || {
        crate::task_sync::git::read_folder_task_delta(
            &edited_fixture.root,
            &edited_fixture.tree.project.project_id,
            &edited_base,
            edited_base_root,
            &edited_commit,
            crate::task_sync::git::FolderTaskSelection {
                held: Some(&held_one),
                resolutions: None,
                include_memories: false,
                read_memories: false,
            },
            Duration::MAX,
        )
    })
    .err()
    .expect("changed group bound must refuse cross-group budget borrowing");
    assert_eq!(
        code(&changed_error),
        "task_sync_destination_tree_limit",
        "{changed_error:#}"
    );
    assert!(
        format!("{changed_error:#}").contains("changed task files"),
        "{changed_error:#}"
    );
}

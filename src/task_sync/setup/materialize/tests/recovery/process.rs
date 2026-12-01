//! Real process exit and restart; injection exists only in this test executable.

use super::*;
use serde::{Deserialize, Serialize};

mod boundaries;
mod limits;

const REQUEST_ENV: &str = "ENGRAM_TEST_TASK_MATERIALIZE_PROCESS";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    marker: PathBuf,
    selection: MaterializeSelection,
    enabled: bool,
    interrupt: Option<String>,
    response: PathBuf,
    git_query: Option<Vec<u8>>,
}

#[test]
#[ignore = "owned subprocess entrypoint; exercised by process recovery driver"]
fn task_materialize_process_entrypoint() {
    let request_path = PathBuf::from(std::env::var_os(REQUEST_ENV).expect("owned process request"));
    let owned = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    assert_eq!(
        fs::canonicalize(request_path.parent().unwrap()).unwrap(),
        owned
    );
    let request: Request = serde_json::from_slice(&fs::read(&request_path).unwrap()).unwrap();
    assert_eq!(
        fs::canonicalize(request.response.parent().unwrap()).unwrap(),
        owned
    );
    for path in [
        &request.marker,
        &request.selection.repository,
        &request.selection.progress_directory,
        &request.selection.candidate_directory,
    ] {
        assert!(fs::canonicalize(path).unwrap().starts_with(&owned));
    }
    if let Some(input) = &request.git_query {
        let result = super::super::super::repository::git_input_allow_missing(
            &request.selection.repository,
            &["check-ignore", "--no-index", "-z", "--stdin"],
            input,
        );
        let body = match result {
            Ok(bytes) => serde_json::json!({"bytes": bytes}),
            Err(error) => serde_json::json!({"error": format!("{error:#}")}),
        };
        fs::write(request.response, serde_json::to_vec(&body).unwrap()).unwrap();
        return;
    }
    let result = super::super::super::run(
        &request.marker,
        &ProjectId("materialize/fixture".into()),
        &request.selection,
        request.enabled,
        attribution(),
        &mut |point| {
            if request.interrupt.as_deref() == Some(point) {
                // No Rust cleanup is run. OS exit releases locks and handles;
                // every operation source/marker already written stays on disk.
                std::process::exit(77);
            }
            Ok(())
        },
    );
    let body = match result {
        Ok(receipt) => serde_json::json!({"receipt": receipt}),
        Err(error) => serde_json::json!({"error": format!("{error:#}")}),
    };
    fs::write(request.response, serde_json::to_vec(&body).unwrap()).unwrap();
}

fn run_finish(fixture: &Fixture, enabled: bool) -> serde_json::Value {
    let result = super::super::super::run(
        &fixture.marker,
        &ProjectId("materialize/fixture".into()),
        &fixture.selection,
        enabled,
        attribution(),
        &mut |_| Ok(()),
    );
    match result {
        Ok(receipt) => serde_json::json!({"receipt": receipt}),
        Err(error) => serde_json::json!({"error": format!("{error:#}")}),
    }
}

fn child(fixture: &Fixture, boundary: Option<&str>, enabled: bool) -> std::process::Output {
    let suffix = boundary.unwrap_or("finish");
    let request_path = fixture.owned.path().join(format!("process-{suffix}.json"));
    let response = fixture
        .owned
        .path()
        .join(format!("process-{suffix}-response.json"));
    let request = Request {
        marker: fixture.marker.clone(),
        selection: fixture.selection.clone(),
        enabled,
        interrupt: boundary.map(str::to_owned),
        response,
        git_query: None,
    };
    fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
    entry_command(fixture, &request_path).output().unwrap()
}

fn entry_command(fixture: &Fixture, request_path: &Path) -> Command {
    // Rust's harness lists module paths without the crate-name component.
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .current_dir(fixture.owned.path())
        .env("HOME", fixture.owned.path())
        .env("XDG_CONFIG_HOME", fixture.owned.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_ATTR_SOURCE")
        .env(REQUEST_ENV, request_path)
        .env(
            "GIT_CONFIG_GLOBAL",
            fixture.owned.path().join("global.config"),
        )
        .args([
            "--ignored",
            "--exact",
            &format!("{module}::task_materialize_process_entrypoint"),
            "--nocapture",
        ]);
    command
}

#[test]
fn task_materialize_ignore_query_treats_glob_characters_as_literal_pathnames() {
    let fixture = Fixture::new(true, 0);
    let tasks = fixture.root.join(".engram/tasks");
    fs::create_dir(&tasks).unwrap();
    fs::write(tasks.join("[ab].json"), b"ordinary synthetic pathname").unwrap();
    fs::write(tasks.join("a.json"), b"separately ignored pathname").unwrap();
    fs::write(fixture.root.join(".engram/.gitignore"), b"/tasks/a.json\n").unwrap();
    // These are synthetic helper inputs. Real exported task names are UUID.json
    // and cannot contain glob characters; their format admission stays strict.
    let response = fixture.owned.path().join("query-response.json");
    let request_path = fixture.owned.path().join("query-request.json");
    let request = Request {
        marker: fixture.marker.clone(),
        selection: fixture.selection.clone(),
        enabled: false,
        interrupt: None,
        response: response.clone(),
        git_query: Some(b".engram/tasks/[ab].json\0.engram/tasks/a.json\0".to_vec()),
    };
    fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
    let output = entry_command(&fixture, &request_path)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_GLOB_PATHSPECS", "1")
        .env("GIT_NOGLOB_PATHSPECS", "1")
        .env("GIT_ICASE_PATHSPECS", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&fs::read(response).unwrap()).unwrap();
    assert!(body.get("error").is_none(), "{body}");
    let bytes: Vec<u8> = serde_json::from_value(body["bytes"].clone()).unwrap();
    assert_eq!(bytes, b".engram/tasks/a.json\0");
}

fn assert_recovery_boundaries(existing: bool, boundaries: &[&str], real_process_exit: &[&str]) {
    for &boundary in boundaries {
        let fixture = Fixture::new(existing, 1);
        if real_process_exit.contains(&boundary) {
            let first = child(&fixture, Some(boundary), true);
            assert_eq!(
                first.status.code(),
                Some(77),
                "{existing}/{boundary}: stdout={} stderr={}",
                String::from_utf8_lossy(&first.stdout),
                String::from_utf8_lossy(&first.stderr)
            );
        } else {
            fixture.interrupt(boundary);
        }
        fixture.disable();
        let response = run_finish(&fixture, false);
        assert!(
            response.get("error").is_none(),
            "{existing}/{boundary}: {response}"
        );
        let completion: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.private().join("complete")).unwrap()).unwrap();
        assert_eq!(completion["operation"], response["receipt"]["operation"]);
        assert_eq!(
            response["receipt"]["recovered"], true,
            "{existing}/{boundary}"
        );
        fixture.assert_output();
    }
}

#[test]
fn task_materialize_process_exit_recovers_fresh_publication_phases() {
    // Exercise real OS process exit on representative lock/rename points and
    // verify the remaining phase boundaries in-process without repeatedly
    // spawning the unit-test executable.
    assert_recovery_boundaries(
        false,
        &[
            "journal-published",
            "public-checked",
            "complete-pending-synced",
            "complete-published",
            "before-engram-rename",
            "engram-renamed",
        ],
        &["journal-published", "engram-renamed"],
    );
}

#[test]
fn task_materialize_process_exit_recovers_existing_admission_and_completion_phases() {
    assert_recovery_boundaries(
        true,
        &[
            "journal-published",
            "setup-checked",
            "public-checked",
            "complete-pending-created",
            "complete-pending-synced",
            "complete-published",
        ],
        &["complete-pending-synced"],
    );
}

#[test]
fn task_materialize_process_exit_recovers_existing_setup_link_phases() {
    assert_recovery_boundaries(
        true,
        &[
            "replacement-ready-0",
            "before-setup-link-0",
            "setup-linked-0",
            "setup-linked-1",
        ],
        &["setup-linked-0"],
    );
}

#[test]
fn task_materialize_process_exit_recovers_existing_rename_and_project_link_phases() {
    assert_recovery_boundaries(
        true,
        &[
            "before-tasks-rename",
            "tasks-renamed",
            "before-project-link",
            "project-linked",
        ],
        &["tasks-renamed"],
    );
}

fn assert_partial_completion_and_interrupted_repair(
    partial_length: usize,
    repair_boundary: &str,
    real_process_exit: bool,
) {
    let fixture = Fixture::new(true, 1);
    fixture.interrupt("public-checked");
    let private = fixture.private();
    let admitted: serde_json::Value =
        serde_json::from_slice(&fs::read(private.join("journal.json")).unwrap()).unwrap();
    let operation = serde_json::from_value(admitted["operation"].clone()).unwrap();
    let completion = super::super::super::journal::Completion {
        operation,
        equal_unowned_empty_tasks: false,
    };
    let mut expected = serde_json::to_vec(&completion).unwrap();
    expected.push(b'\n');
    match partial_length {
        0 => fs::write(private.join(".complete.pending"), b"").unwrap(),
        1 => fs::write(
            private.join(".complete.pending"),
            &expected[..expected.len() / 2],
        )
        .unwrap(),
        _ => {
            let older = format!(
                "{{\"operation\":{},\"public\":{{\"device\":1,\"inode\":2}},\"tasks\":{{\"device\":1,\"inode\":3}},\"project\":{{\"device\":1,\"inode\":4}},\"equal_unowned_empty_tasks\":false}}\n",
                admitted["operation"]
            );
            let half = &older.as_bytes()[..older.len() / 2];
            assert!(!expected.starts_with(half));
            fs::write(private.join(".complete.pending"), half).unwrap();
            fs::write(private.join("completion-recovery/source"), half).unwrap();
        }
    }
    let original = snapshot(&private.join(".complete.pending"));
    let partial = fs::read(private.join(".complete.pending")).unwrap();
    let public = snapshot(&fixture.root.join(".engram"));
    let setup = [".gitignore", ".gitattributes"]
        .map(|name| fs::read(fixture.root.join(".engram").join(name)).unwrap());
    fixture.disable();
    if real_process_exit {
        assert_eq!(
            child(&fixture, Some(repair_boundary), false).status.code(),
            Some(77)
        );
    } else {
        let _ = super::super::super::run(
            &fixture.marker,
            &ProjectId("materialize/fixture".into()),
            &fixture.selection,
            false,
            attribution(),
            &mut |point| {
                if point == repair_boundary {
                    anyhow::bail!("owned test interruption at {point}");
                }
                Ok(())
            },
        )
        .unwrap_err();
    }
    assert_eq!(
        fs::read(private.join(".complete.pending")).unwrap(),
        partial
    );
    assert_eq!(snapshot(&private.join(".complete.pending")), original);
    let response = run_finish(&fixture, false);
    assert!(
        response.get("error").is_none(),
        "{partial_length}/{repair_boundary}: {response}"
    );
    assert_eq!(response["receipt"]["operation"], admitted["operation"]);
    assert_eq!(snapshot(&fixture.root.join(".engram")), public);
    for (index, name) in [".gitignore", ".gitattributes"].iter().enumerate() {
        assert_eq!(
            fs::read(fixture.root.join(".engram").join(name)).unwrap(),
            setup[index]
        );
    }
    assert_eq!(
        fs::read(private.join(".complete.pending")).unwrap(),
        partial
    );
    assert_eq!(fs::read(private.join("complete")).unwrap(), expected);
    assert_eq!(
        fs::read(private.join("completion-recovery/source")).unwrap(),
        expected
    );
    fixture.assert_output();
    let before = snapshot(&private);
    assert!(fixture.run().repeated);
    assert_eq!(snapshot(&private), before);
}

#[test]
fn task_materialize_process_recovers_empty_partial_completion_after_opt_out() {
    assert_partial_completion_and_interrupted_repair(0, "complete-repair-started", true);
}

#[test]
fn task_materialize_process_recovers_half_partial_completion_after_opt_out() {
    assert_partial_completion_and_interrupted_repair(1, "complete-repair-prefix", false);
}

#[test]
fn task_materialize_process_recovers_older_partial_completion_after_opt_out() {
    assert_partial_completion_and_interrupted_repair(2, "complete-repair-synced", false);
}

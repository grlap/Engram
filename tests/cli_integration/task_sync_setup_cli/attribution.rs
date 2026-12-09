use super::*;

fn command(fixture: &Fixture, context: &str, from_environment: bool) -> Command {
    let mut command = fixture.command(&fixture.root, &fixture.code.join(".engram-project"));
    command.env_remove("ENGRAM_ACTOR_CONTEXT");
    if from_environment {
        command.env("ENGRAM_ACTOR_CONTEXT", context);
    } else {
        command.args(["--actor-context", context]);
    }
    command
}

fn prepare_state(fixture: &Fixture) -> test_support::PathSnapshot {
    let store =
        engram::project_database_path(&fixture.home, &engram::ProjectId("fixture-project".into()));
    // The linked-worktree administration holds the index, intent, lock and
    // any pending files. The store directory includes settings and sidecars.
    test_support::snapshot_paths([
        fixture.root.clone(),
        fixture.code.join(".engram"),
        fixture.admin.clone(),
        fixture.common.join("config"),
        fixture.common.join("index"),
        store.parent().unwrap().to_owned(),
    ])
}

#[test]
fn setup_actor_context_prepare_preserves_raw_text_and_first_attribution() {
    for from_environment in [false, true] {
        for context in [
            String::new(),
            format!("  {}🙂 końcówka  ", "a".repeat(255)),
            "é".repeat(2048),
        ] {
            let fixture = Fixture::new(false);
            let output = command(&fixture, &context, from_environment)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let first: Value = serde_json::from_slice(&output.stdout).unwrap();
            let expected = (!context.is_empty()).then_some(context.as_str());
            assert_eq!(
                fixture.intent()["attribution"]["actor_context"],
                serde_json::to_value(expected).unwrap()
            );
            let before = prepare_state(&fixture);
            let output = command(&fixture, "different valid context", from_environment)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let repeated: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(repeated["operation"], first["operation"]);
            assert_eq!(repeated["repeated"], true);
            assert_eq!(prepare_state(&fixture), before);
            task_sync_opt_in::assert_no_database(&fixture.home);
        }
    }
}

#[test]
fn setup_actor_context_prepare_refuses_invalid_raw_text_before_state() {
    let fixture = Fixture::new(false);
    for from_environment in [false, true] {
        for context in [
            "model\tsecret-context".into(),
            "model\nsecret-context".into(),
            "model\u{1b}secret-context".into(),
            format!("{}\tsecret-context", "a".repeat(300)),
            "   ".into(),
            "a".repeat(4097),
        ] {
            let before = prepare_state(&fixture);
            let output = command(&fixture, &context, from_environment)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1));
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains(
                    "actor context must be nonblank bounded text without control characters"
                ),
                "{error}"
            );
            assert!(!error.contains("secret-context"), "{error}");
            assert_eq!(prepare_state(&fixture), before);
            assert!(!fixture.intent_path().exists());
            assert!(!fixture.admin.join("engram-task-sync-setup.lock").exists());
            task_sync_opt_in::assert_no_database(&fixture.home);
        }
    }
}

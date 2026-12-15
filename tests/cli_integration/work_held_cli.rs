use crate::test_support;

use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Output},
};

fn core(home: &Path, session: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .args([
            "work",
            "--actor-id",
            "host-test",
            "--session-id",
            session,
            "core",
        ])
        .args(args)
        .output()
        .expect("CLI fixture")
}

fn success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

fn propose_root(home: &Path, key: &str) -> String {
    let input = json!({
        "kind": "root",
        "title": format!("Held target {key}"),
        "outcome": format!("Outcome {key}"),
        "acceptance": [format!("criterion {key}")],
        "idempotency_key": key,
    });
    let receipt = success(&core(
        home,
        "holder",
        &["propose", "--input", &input.to_string()],
    ));
    receipt["work"]["short_ref"]
        .as_str()
        .expect("root short ref")
        .to_owned()
}

#[test]
fn core_held_lists_the_sessions_claims_with_their_bindings() {
    let directory = test_support::temp_home().expect("temp");
    let home = directory.path();
    let init = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .arg("init")
        .output()
        .expect("init");
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let claimed = propose_root(home, "claimed");
    let elsewhere = propose_root(home, "elsewhere");
    success(&core(home, "holder", &["focus", &claimed]));
    let claim = json!({"kind": "claim", "ttl_seconds": 300, "idempotency_key": "claim"});
    let receipt = success(&core(
        home,
        "holder",
        &["update", "--input", &claim.to_string()],
    ));
    let binding = receipt["receipt"]["control_binding"].clone();
    assert!(binding.is_object(), "claim receipt carries the binding");
    success(&core(home, "holder", &["focus", &elsewhere]));

    // Hosts pass the global --json after the core command, as with inspect.
    let held = success(&core(home, "holder", &["held", "--json"]));
    assert_eq!(held["total"], 1);
    assert_eq!(held["omitted"], 0);
    let rows = held["items"].as_array().expect("items");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["short_ref"], claimed.as_str());
    assert_eq!(rows[0]["control_binding"], binding);
    assert_eq!(rows[0]["claim_id"], binding["claim_id"]);
    assert_eq!(rows[0]["claim_fence"], binding["claim_fence"]);
    assert_eq!(rows[0]["focused"], false);
    assert!(rows[0]["claimed_at"].is_string());
    assert!(rows[0]["expires_at"].is_string());

    // The holder's focus stayed where the agent left it.
    let next = success(&core(home, "holder", &["next", "--sections", "focus"]));
    assert_eq!(
        next["focus"]["status"]["work"]["short_ref"],
        elsewhere.as_str()
    );

    // A session holding nothing gets an empty list and explicit nulls.
    let peer = success(&core(home, "peer", &["held"]));
    assert_eq!(peer["items"], json!([]));
    assert_eq!(
        (peer["total"].clone(), peer["omitted"].clone()),
        (json!(0), json!(0))
    );
    assert_eq!(
        peer.as_object()
            .expect("held JSON object")
            .get("focused_work_id"),
        Some(&Value::Null)
    );
}

fn claim_transfer_command(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .args(["authority", "transfer-claim"])
        .args(args)
        .output()
        .expect("operator command")
}

fn word(home: &Path, session: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .args([
            "work",
            "--json",
            "--actor-id",
            "host-test",
            "--session-id",
            session,
        ])
        .args(args)
        .output()
        .expect("agent word")
}

fn refuse_with(output: &Output, text: &str) {
    assert!(!output.status.success(), "{output:?}");
    let body = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(body.contains(text), "expected {text:?} in {body}");
}

#[test]
fn operator_claim_transfer_reuses_recovery_and_rejects_the_previous_holder() {
    let directory = test_support::temp_home().expect("temp");
    let home = directory.path();
    let init = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .arg("init")
        .output()
        .expect("init");
    assert!(init.status.success(), "{init:?}");
    let work = propose_root(home, "transfer");
    success(&word(home, "holder", &["claim", &work]));

    let inspected = success(&claim_transfer_command(home, &[&work, "--inspect"]));
    let claim_id = inspected["claim_id"].as_str().unwrap();
    let fence = inspected["fence"].as_i64().unwrap().to_string();
    let revision = inspected["revision"].as_i64().unwrap().to_string();
    let reason = "TermAl confirmed the holder's provider pause";
    let mut args = vec![
        &work,
        "--claim-id",
        claim_id,
        "--fence",
        &fence,
        "--claim-revision",
        &revision,
        "--by",
        "test-operator",
        "--reason",
        reason,
        "--idempotency-key",
        "transfer",
        "--to",
        "successor",
    ];
    success(&word(
        home,
        "holder",
        &["note", &work, "retained holder evidence"],
    ));
    let renewed = success(&claim_transfer_command(home, &[&work, "--inspect"]));
    assert_ne!(renewed["revision"], inspected["revision"]);
    refuse_with(
        &claim_transfer_command(home, &args),
        "claim transfer basis changed",
    );
    assert_eq!(
        success(&claim_transfer_command(home, &[&work, "--inspect"])),
        renewed,
    );
    let revision = renewed["revision"].as_i64().unwrap().to_string();
    args[6] = &revision;
    for label in [
        "peer-0123456789abcdef01234567",
        "peer-actor-0123456789abcdef01234567",
    ] {
        *args.last_mut().unwrap() = label;
        refuse_with(&claim_transfer_command(home, &args), "peer display label");
        assert_eq!(
            success(&claim_transfer_command(home, &[&work, "--inspect"])),
            renewed
        );
    }
    *args.last_mut().unwrap() = "successor";
    let transfer = success(&claim_transfer_command(home, &args));
    assert_eq!(transfer["release"]["holder"], "holder");
    assert_eq!(transfer["successor"]["holder"], "successor");
    assert_eq!(transfer["successor"]["run_id"], inspected["run_id"]);
    assert_eq!(
        transfer["release"]["fence"].as_i64(),
        inspected["fence"].as_i64().map(|fence| fence + 1)
    );
    assert_eq!(
        transfer["successor"]["fence"].as_i64(),
        inspected["fence"].as_i64().map(|fence| fence + 2)
    );
    assert_eq!(success(&claim_transfer_command(home, &args)), transfer);

    let locator = transfer["release_event"].as_str().unwrap();
    for command in [
        vec!["gate", "--work-ref", &work, "former-holder"],
        vec!["done", &work, "former holder completion"],
        vec!["handoff", &work, "--to", "other-peer"],
        vec!["handoff", &work, "--cancel", "former holder cancel"],
        vec!["claim", &work],
    ] {
        let output = word(home, "holder", &command);
        refuse_with(&output, "operator claim transfer");
        refuse_with(&output, locator);
    }

    success(&word(
        home,
        "holder",
        &["note", &work, "a new non-holder observation"],
    ));
    let observed = success(&word(home, "successor", &["show", &work, "--notes"]));
    let rows = observed["notes"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["summary"] == "retained holder evidence")
    );
    assert!(rows.iter().any(|row| {
        row["summary"] == "a new non-holder observation" && row["non_holder"] == true
    }));
    let history_value = success(&word(home, "successor", &["show", &work, "--history"]));
    let history_rows = history_value["history"]["items"]
        .as_array()
        .expect("history items");
    let release_row = history_rows
        .iter()
        .find(|row| {
            row["kind"] == "released"
                && row["summary"]
                    .as_str()
                    .is_some_and(|text| text.contains("operator released claim from"))
        })
        .expect("operator release history row");
    let recovery_row = history_rows
        .iter()
        .find(|row| {
            row["kind"] == "claimed"
                && row["summary"]
                    .as_str()
                    .is_some_and(|text| text.contains("operator transferred claim to"))
        })
        .expect("operator recovery history row");
    let operator_label = release_row["by"].as_str().expect("operator release by");
    assert!(
        operator_label.starts_with("peer-actor-"),
        "expected operator actor label, got {operator_label}"
    );
    assert_eq!(recovery_row["by"].as_str(), Some(operator_label));
    assert!(
        release_row["summary"]
            .as_str()
            .is_some_and(|text| text.contains(reason)),
        "{release_row}"
    );
    let compact_next = delivered_compact_changes(home, "observer").join("\n");
    let verbose_next = delivered_change_summaries(home, "successor");
    assert!(
        compact_next.contains(&format!(
            "by {operator_label}: operator released claim from"
        )) && compact_next.contains(reason),
        "{compact_next}"
    );
    assert!(
        compact_next.contains(&format!(
            "by {operator_label}: operator transferred claim to"
        )),
        "{compact_next}"
    );
    let verbose_joined = verbose_next.join("\n");
    for display in [
        history_value["history"]["items"].to_string(),
        verbose_joined,
    ] {
        assert!(
            display.contains("operator released claim from"),
            "{display}"
        );
        assert!(display.contains(reason), "{display}");
        assert!(
            display.contains("operator transferred claim to"),
            "{display}"
        );
    }
    success(&word(
        home,
        "successor",
        &["note", "--status", &work, "successor contribution"],
    ));
    let status = success(&word(home, "successor", &["show", &work]));
    assert_eq!(
        status["current_status"]["body_or_first_line"],
        "successor contribution"
    );
    success(&word(
        home,
        "successor",
        &["done", &work, "successor completed"],
    ));
    assert!(
        success(&word(home, "successor", &["show", &work]))
            .to_string()
            .contains("completed")
    );
    // After the successor completes the item, the transferred former holder
    // remains fenced on gate, done, handoff, and claim, while the successor
    // and unrelated peers can still record post-completion gates and the former
    // holder can still record a peer note.
    for command in [
        vec!["gate", "--work-ref", &work, "post-completion-former-holder"],
        vec!["done", &work, "late former holder completion"],
        vec!["handoff", &work, "--to", "other-peer"],
        vec!["handoff", &work, "--cancel", "late former holder cancel"],
        vec!["claim", &work],
    ] {
        let output = word(home, "holder", &command);
        refuse_with(&output, "operator claim transfer");
        refuse_with(&output, locator);
    }
    success(&word(
        home,
        "successor",
        &["gate", "--work-ref", &work, "post-completion-successor"],
    ));
    success(&word(
        home,
        "observer",
        &["gate", "--work-ref", &work, "post-completion-observer"],
    ));
    success(&word(
        home,
        "holder",
        &["note", &work, "late peer observation after completion"],
    ));
}

fn delivered_compact_changes(home: &Path, session: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for _ in 0..32 {
        let page = success(&word(home, session, &["next"]));
        let changes = page["changes"].as_array().expect("compact change lines");
        if changes.is_empty() {
            return lines;
        }
        for change in changes {
            lines.push(change.as_str().expect("compact change line").to_owned());
        }
    }
    panic!("compact next delivery did not terminate after 32 pages: {lines:?}");
}

fn delivered_change_summaries(home: &Path, session: &str) -> Vec<String> {
    let mut summaries = Vec::new();
    let mut position = 0;
    loop {
        let page = success(&word(home, session, &["next", "--verbose", "--limit", "2"]));
        let changes = page["changes"].as_array().expect("verbose change rows");
        for change in changes {
            let next = change["entry"]["position"]["position"].as_i64().unwrap();
            assert!(next > position, "change delivery repeated position {next}");
            position = next;
            let summary = change["delivery"]["summary"].as_str().unwrap();
            if summary.contains("operator released claim from")
                || summary.contains("operator transferred claim to")
            {
                assert_eq!(
                    change["delivery"]["actor_id"].as_str(),
                    Some("test-operator"),
                    "{change}"
                );
            }
            summaries.push(summary.to_owned());
        }
        if changes.is_empty() {
            return summaries;
        }
    }
}

#[test]
fn operator_claim_transfer_inspection_leaves_an_empty_home_untouched() {
    let directory = test_support::temp_home().expect("temp");
    let home = directory.path();
    let result = claim_transfer_command(home, &["w-000000000001", "--inspect"]);
    assert!(!result.status.success());
    assert_eq!(std::fs::read_dir(home).unwrap().count(), 0);
}

#[test]
fn operator_claim_transfer_without_successor_releases_the_item() {
    let directory = test_support::temp_home().expect("temp");
    let home = directory.path();
    let init = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--home")
        .arg(home)
        .arg("init")
        .output()
        .expect("init");
    assert!(init.status.success(), "{init:?}");
    let work = propose_root(home, "release");
    success(&word(home, "holder", &["claim", &work]));
    let claim = success(&claim_transfer_command(home, &[&work, "--inspect"]));
    let reason = format!(
        "TermAl confirmed the holder's stop. {}",
        "Provider pause. ".repeat(30)
    );
    let result = success(&claim_transfer_command(
        home,
        &[
            &work,
            "--claim-id",
            claim["claim_id"].as_str().unwrap(),
            "--fence",
            &claim["fence"].as_i64().unwrap().to_string(),
            "--claim-revision",
            &claim["revision"].as_i64().unwrap().to_string(),
            "--by",
            "test-operator",
            "--reason",
            &reason,
            "--idempotency-key",
            "release",
        ],
    ));
    assert!(result["successor"].is_null());
    assert_eq!(result["release"]["state"], "released");
    assert_eq!(result["release"]["waiver_recorded"], true);
    let changes = delivered_change_summaries(home, "observer");
    let released = changes
        .iter()
        .find(|line| line.contains("operator released claim from"))
        .unwrap();
    assert!(
        released.contains("TermAl confirmed the holder's stop"),
        "{released}"
    );
    assert!(released.contains("Held target release"), "{released}");
    refuse_with(
        &claim_transfer_command(home, &[&work, "--inspect"]),
        "no live claim",
    );
    success(&word(home, "next-holder", &["claim", &work]));
    let recovered = success(&claim_transfer_command(home, &[&work, "--inspect"]));
    assert_eq!(recovered["holder"], "next-holder");
    assert_eq!(recovered["run_id"], claim["run_id"]);
}

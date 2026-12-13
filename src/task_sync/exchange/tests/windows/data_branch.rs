//! Real HTTPS transport and data-worktree integration, in an isolated child.

#[cfg(not(windows))]
use super::unix::Fixture;
use super::*;
#[cfg(not(windows))]
use std::{fs, path::Path, process::Stdio};

#[path = "data_branch/evidence.rs"]
mod evidence;
#[path = "data_branch/fixture.rs"]
mod fixture;
#[path = "data_branch/incoming.rs"]
mod incoming;
#[path = "data_branch/orphan.rs"]
mod orphan;
#[path = "data_branch/outgoing.rs"]
mod outgoing;
#[path = "data_branch/diagnostics.rs"]
mod timing;
#[path = "data_branch/workflow.rs"]
mod workflow;

#[cfg(windows)]
#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_data_branch_uses_confined_https_and_exact_retained_inputs() {
    run_isolated("transport").await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_strict_delta_uses_real_https_rejection_and_offline_replay() {
    run_isolated_phases("strict-recover").await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_incoming_delta_uses_public_retention_and_offline_replay() {
    run_isolated("incoming").await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_incoming_evidence_applies_through_the_public_step_and_replays_offline()
 {
    run_isolated("evidence").await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_rejected_fetched_carrier_has_audited_recovery() {
    run_isolated("orphan-rejected").await;
}

#[cfg(not(windows))]
#[tokio::test]
async fn task_exchange_unix_data_branch_uses_confined_https_and_exact_retained_inputs() {
    run_isolated("transport").await;
}

#[cfg(not(windows))]
#[tokio::test]
async fn task_exchange_unix_incoming_evidence_applies_through_the_public_step_and_replays_offline()
{
    run_isolated("evidence").await;
}

async fn run_isolated(case: &str) {
    child(
        &Fixture::new(),
        case,
        #[cfg(windows)]
        None,
    )
    .await;
}

/// A strict publication into its actual refusal, then, only after that child
/// succeeded, a second child over the same fixture that requires the exact
/// handoff the first wrote.
#[cfg(windows)]
async fn run_isolated_phases(recovery: &str) {
    let fixture = Fixture::new();
    child(&fixture, "publish-into-refusal", None).await;
    let digest = outgoing::handoff_digest(&fixture.0);
    child(&fixture, recovery, Some(&digest)).await;
}

async fn child(fixture: &Fixture, case: &str, #[cfg(windows)] handoff: Option<&str>) {
    // libtest's exact filter omits the crate name from the module path.
    let (_, module) = module_path!().split_once("::").expect("fixture module");
    let mut command =
        fixture.isolated_config_command_for(&format!("{module}::data_branch_fixture"));
    command.env("ENGRAM_DATA_BRANCH_CASE", case);
    #[cfg(windows)]
    if let Some(digest) = handoff {
        outgoing::require(&mut command, digest);
    }
    let started = Instant::now();
    // Supervise the isolated fixture child in a kill-on-drop Windows Job Object
    // without a wall-clock timeout: abrupt test termination still reaps the
    // fixture and its Node HTTPS server, while a healthy, progressing child
    // never fails on a fixed timer.
    #[cfg(windows)]
    let output = diagnostics::supervise(command)
        .await
        .unwrap_or_else(|report| {
            panic!(
                "isolated HTTPS data workflow {case} failed (elapsed_ms={}):\n{report}",
                started.elapsed().as_millis(),
            )
        });
    #[cfg(not(windows))]
    let output = {
        let output = process::execute_diagnostic(
            command,
            RunLimits::default(),
            &Cancellation::default(),
            None,
        )
        .await;
        assert!(
            output.result.is_ok(),
            "isolated HTTPS workflow {case}: {:?}\n{}\n{}",
            output.result,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!(
        "isolated HTTPS data workflow {case} elapsed_ms={}",
        started.elapsed().as_millis(),
    );
    assert!(
        stdout.contains("data-branch-workflow complete"),
        "isolated HTTPS data workflow {case} did not complete:\n{stdout}"
    );
}

#[test]
#[ignore = "isolated subprocess entry; exercised by the confined HTTPS workflow"]
fn data_branch_fixture() {
    let _phase = timing::phase("child-entry");
    let _no_wall_clock_deadlines = test_support::DisableWallClockDeadlines::enter();
    let root = PathBuf::from(std::env::var_os("ENGRAM_EXCHANGE_FIXTURE_ROOT").unwrap());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            match std::env::var("ENGRAM_DATA_BRANCH_CASE").unwrap().as_str() {
                "transport" => workflow::run(&root).await,
                #[cfg(windows)]
                "publish-into-refusal" => {
                    Box::pin(outgoing::publish_into_refusal(&root)).await;
                }
                #[cfg(windows)]
                "strict-recover" => Box::pin(outgoing::recover(&root)).await,
                "incoming" => Box::pin(workflow::incoming(&root)).await,
                "evidence" => Box::pin(evidence::run(&root)).await,
                "orphan-rejected" => Box::pin(orphan::run(&root)).await,
                _ => panic!("unknown owned data workflow"),
            }
        });
}

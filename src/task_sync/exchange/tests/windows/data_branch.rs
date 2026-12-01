//! Real HTTPS transport and data-worktree integration, in an isolated child.

use super::*;

mod evidence;
mod fixture;
mod incoming;
mod orphan;
mod outgoing;
#[path = "data_branch/diagnostics.rs"]
mod timing;
mod workflow;

#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_data_branch_uses_confined_https_and_exact_retained_inputs() {
    run_isolated("transport").await;
}

#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_strict_delta_uses_real_https_rejection_and_offline_replay() {
    run_isolated_phases("strict-recover").await;
}

#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_incoming_delta_uses_public_retention_and_offline_replay() {
    run_isolated("incoming").await;
}

#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_incoming_evidence_applies_through_the_public_step_and_replays_offline()
 {
    run_isolated("evidence").await;
}

#[tokio::test]
#[ignore = "isolated HTTPS workflow; the Rust test gate runs it in its own pass"]
async fn task_exchange_windows_rejected_fetched_carrier_has_audited_recovery() {
    run_isolated("orphan-rejected").await;
}

async fn run_isolated(case: &str) {
    child(&Fixture::new(), case, None).await;
}

/// A strict publication into its actual refusal, then, only after that child
/// succeeded, a second child over the same fixture that requires the exact
/// handoff the first wrote.
async fn run_isolated_phases(recovery: &str) {
    let fixture = Fixture::new();
    child(&fixture, "publish-into-refusal", None).await;
    let digest = outgoing::handoff_digest(&fixture.0);
    child(&fixture, recovery, Some(&digest)).await;
}

async fn child(fixture: &Fixture, case: &str, handoff: Option<&str>) {
    let mut command = fixture.isolated_config_command_for(
        "task_sync::exchange::tests::windows::data_branch::data_branch_fixture",
    );
    command.env("ENGRAM_DATA_BRANCH_CASE", case);
    if let Some(digest) = handoff {
        outgoing::require(&mut command, digest);
    }
    let started = Instant::now();
    // Run the isolated fixture child without a wall-clock timeout: killing a
    // healthy, progressing HTTPS/Git child on a fixed timer fails whenever the
    // host is busy or slower.
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap_or_else(|error| {
            panic!("isolated HTTPS data workflow {case} spawn failed: {error}")
        });
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated HTTPS data workflow {case} failed (exit {:?}, elapsed_ms={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code(),
        started.elapsed().as_millis(),
    );
    println!(
        "isolated HTTPS data workflow {case} elapsed_ms={}",
        started.elapsed().as_millis(),
    );
    assert!(
        stdout.contains("data-branch-workflow complete"),
        "isolated HTTPS data workflow {case} did not complete"
    );
}

#[test]
#[ignore = "isolated subprocess entry; exercised by the confined HTTPS workflow"]
fn data_branch_fixture() {
    let _phase = timing::phase("child-entry");
    let root = PathBuf::from(std::env::var_os("ENGRAM_EXCHANGE_FIXTURE_ROOT").unwrap());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            match std::env::var("ENGRAM_DATA_BRANCH_CASE").unwrap().as_str() {
                "transport" => workflow::run(&root).await,
                "publish-into-refusal" => {
                    Box::pin(outgoing::publish_into_refusal(&root)).await;
                }
                "strict-recover" => Box::pin(outgoing::recover(&root)).await,
                "drift" => Box::pin(outgoing::refuses_captured_head_drift(&root)).await,
                "observation" => {
                    Box::pin(outgoing::observes_the_selected_remote_tip(&root)).await;
                }
                "retry-observation" => {
                    Box::pin(outgoing::observes_the_retry_remote_tip(&root)).await;
                }
                "incoming" => Box::pin(workflow::incoming(&root)).await,
                "evidence" => Box::pin(evidence::run(&root)).await,
                "evidence-mismatch" => Box::pin(evidence::run_mismatches(&root)).await,
                "orphan-rejected" => Box::pin(orphan::run(&root, "rejected")).await,
                "orphan-superseded" => Box::pin(orphan::run(&root, "superseded")).await,
                "orphan-unrequested" => Box::pin(orphan::run(&root, "unrequested")).await,
                _ => panic!("unknown owned data workflow"),
            }
        });
}

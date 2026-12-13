use super::*;
use std::path::PathBuf;

fn target() -> ExchangeTarget {
    ExchangeTarget {
        selection: TargetSelection {
            repository: PathBuf::from("C:/fixture"),
            remote: "origin".into(),
            reference: "refs/heads/main".into(),
        },
        url: "https://example.invalid/project.git".into(),
        helpers: vec!["manager".into()],
        helper_config: Vec::new(),
        credential_store: None,
    }
}

#[test]
fn task_exchange_typed_commands_are_exact_non_force_and_do_not_expand_callers() {
    let commit = "a".repeat(40);
    let target = target();
    let command = command::network(
        &target,
        &ExchangeOperation::Push {
            commit: commit.clone(),
        },
    )
    .unwrap();
    let args: Vec<_> = command
        .get_args()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        &args[args.len() - 11..],
        [
            "push",
            "--porcelain",
            "--no-verify",
            "--recurse-submodules=no",
            "--no-follow-tags",
            "--no-mirror",
            "--no-prune",
            "--signed=false",
            "--",
            "https://example.invalid/project.git",
            &format!("{commit}:refs/heads/main")
        ]
    );
    assert!(
        args.iter()
            .all(|a| !a.contains("--force") && !a.starts_with('+'))
    );
    let fetch = command::network(
        &target,
        &ExchangeOperation::Fetch {
            commit: commit.clone(),
            retention_ref: "refs/engram-exchange/fixture".into(),
        },
    )
    .unwrap();
    let fetch_args: Vec<_> = fetch
        .get_args()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        &fetch_args[fetch_args.len() - 10..],
        [
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--",
            "https://example.invalid/project.git",
            &format!("{commit}:refs/engram-exchange/fixture"),
        ]
    );
    for invalid in [
        "-option".into(),
        "a;whoami".into(),
        "A".repeat(40),
        "a".repeat(39),
    ] {
        assert_eq!(
            command::network(&target, &ExchangeOperation::Push { commit: invalid }).unwrap_err(),
            RunError::InvalidOperation
        );
    }
    assert_eq!(
        command::network(
            &target,
            &ExchangeOperation::Fetch {
                commit,
                retention_ref: "refs/heads/main".into(),
            }
        )
        .unwrap_err(),
        RunError::InvalidOperation
    );
    assert!(!format!("{target:?}").contains("example.invalid"));
    assert!(
        !format!(
            "{:?}",
            RunOutput {
                stdout: b"secret-token".to_vec(),
                stderr_bytes: 1
            }
        )
        .contains("secret-token")
    );
    let env: Vec<_> = command.get_envs().collect();
    assert!(
        env.iter()
            .any(|(k, v)| *k == "GCM_INTERACTIVE" && *v == Some(std::ffi::OsStr::new("false")))
    );
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
#[tokio::test]
async fn task_exchange_unsupported_platform_never_launches_the_command() {
    let mut command = std::process::Command::new("must-not-be-launched");
    command.arg("untrusted-input");
    assert_eq!(
        execute(command, RunLimits::default(), &Cancellation::default())
            .await
            .unwrap_err(),
        RunError::UnsupportedPlatform
    );
    let mut command = std::process::Command::new("must-not-be-launched");
    command.arg("untrusted-input");
    assert_eq!(
        execute_config(command, RunLimits::default(), &Cancellation::default())
            .await
            .unwrap_err(),
        RunError::UnsupportedPlatform
    );
}

#[test]
fn task_exchange_limits_and_ref_validation_refuse_before_launch() {
    assert_eq!(
        RunLimits {
            deadline: Duration::ZERO,
            ..RunLimits::default()
        }
        .validate(),
        Err(RunError::InvalidLimits)
    );
    for reference in [
        "-main",
        "refs/heads/../x",
        "refs/heads/a.lock",
        "refs/heads/a\nb",
        "refs//heads/x",
        "refs/heads/x@{y}",
    ] {
        assert!(!command::reference(reference), "{reference}");
    }
    assert!(command::reference("refs/heads/feature/a-b"));
    let cancel = Cancellation::default();
    assert!(!cancel.is_cancelled());
    cancel.cancel();
    assert!(cancel.clone().is_cancelled());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "tests/windows/data_branch.rs"]
mod unix_data_branch;

// The real-Git process tests cover the hosts whose native credential helper
// and process behaviour they pin: Windows, macOS and Linux.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod policy_cases;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod service;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix;
#[cfg(windows)]
pub(super) mod windows;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(super) async fn run_isolated_git_fixture(test: &str, complete: &str) {
    #[cfg(not(windows))]
    use unix::Fixture;
    #[cfg(windows)]
    use windows::Fixture;

    let fixture = Fixture::new();
    let output = process::execute_diagnostic(
        fixture.isolated_config_command_for(test),
        RunLimits::default(),
        &Cancellation::default(),
        None,
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.result.is_ok() && stdout.contains(complete),
        "isolated Git fixture {test}: {:?}\n{stdout}\n{}",
        output.result,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn an_exchange_request_floor_is_checked_before_any_repository_or_process_effect() {
    let selection = TargetSelection {
        repository: PathBuf::from(".."),
        remote: "origin".into(),
        reference: "refs/heads/main".into(),
    };
    let cancel = Cancellation::default();
    let mut pinned = target();
    pinned.selection = selection.clone();
    for seconds in [0, 1, 10, 30, 59, 121] {
        let limits = RunLimits {
            deadline: Duration::from_secs(seconds),
            ..RunLimits::default()
        };
        assert_eq!(
            ExchangeTarget::capture(&selection, limits, &cancel)
                .await
                .unwrap_err(),
            RunError::InvalidLimits,
        );
        assert_eq!(
            run(&pinned, &ExchangeOperation::Observe, limits, &cancel)
                .await
                .unwrap_err(),
            RunError::InvalidLimits,
        );
    }
    assert_eq!(RunLimits::default().deadline, Duration::from_secs(60));
    for seconds in [60, 120] {
        // Both permitted boundaries reach the independent lexical refusal,
        // without touching a repository or launching a process.
        let limits = RunLimits {
            deadline: Duration::from_secs(seconds),
            ..RunLimits::default()
        };
        assert_eq!(
            ExchangeTarget::capture(&selection, limits, &cancel)
                .await
                .unwrap_err(),
            RunError::InvalidSelection,
        );
    }
}

#[tokio::test]
async fn spent_exchange_time_is_not_readmitted_or_extended_at_an_internal_capture() {
    let selection = TargetSelection {
        repository: PathBuf::from(".."),
        remote: "origin".into(),
        reference: "refs/heads/main".into(),
    };
    let original = RunLimits::default();
    original.validate_request().unwrap();
    let started = Instant::now().checked_sub(Duration::from_secs(31)).unwrap();
    let spent = remaining(original, started).unwrap();
    assert!(spent.deadline <= Duration::from_secs(29));
    assert!(!spent.deadline.is_zero());
    assert_eq!(spent.stdout_bytes, original.stdout_bytes);
    assert_eq!(spent.stderr_bytes, original.stderr_bytes);
    assert_eq!(spent.validate_request(), Err(RunError::InvalidLimits));
    assert_eq!(
        ExchangeTarget::capture_remaining(&selection, spent, &Cancellation::default())
            .await
            .unwrap_err(),
        RunError::InvalidSelection,
    );
    // A later internal phase cannot replenish the original minute.
    let exhausted = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
    assert!(matches!(
        remaining(original, exhausted),
        Err(RunError::Deadline)
    ));
    assert_eq!(original.deadline, Duration::from_secs(60));
}

#[test]
fn wall_clock_deadline_exemption_is_thread_scoped_and_preserves_limit_validation() {
    let original = RunLimits::default();
    let exhausted = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
    assert_eq!(
        remaining(original, exhausted).unwrap_err(),
        RunError::Deadline
    );

    {
        let _guard = test_support::DisableWallClockDeadlines::enter();
        assert!(test_support::wall_clock_deadlines_disabled());
        let kept = remaining(original, exhausted).unwrap();
        assert_eq!(kept.deadline, original.deadline);
        assert_eq!(
            RunLimits {
                deadline: Duration::from_secs(121),
                ..original
            }
            .validate_request(),
            Err(RunError::InvalidLimits),
        );
    }

    assert!(!test_support::wall_clock_deadlines_disabled());
    assert_eq!(
        remaining(original, exhausted).unwrap_err(),
        RunError::Deadline
    );
}

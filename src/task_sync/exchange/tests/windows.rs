use super::*;
use std::{
    fs, io::Write, os::windows::fs::OpenOptionsExt, path::Path, process::Stdio, time::Instant,
};

mod admission;
mod configuration;
mod data_branch;
mod diagnostics_tests;
mod policy;
pub(in crate::task_sync::exchange) mod readiness;
use super::super::{fixture_diagnostics as diagnostics, process::TestDeadline};
use readiness::descendant_holds_lock;

/// Exercise the owned job and its real output/cancellation behavior. The
/// fixture clock advances only in tests that explicitly inject a deadline.
async fn run_fixture(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
) -> Result<RunOutput, RunError> {
    super::super::process::execute_sanitized(
        command,
        limits,
        cancel,
        false,
        TestDeadline::Fixture(None),
    )
    .await
}

struct Fixture(PathBuf);
impl Fixture {
    fn phase(&self, phase: &str) {
        fs::write(self.0.join("phase"), phase).unwrap();
    }
    fn new() -> Self {
        let path = std::env::current_dir()
            .unwrap()
            .join("target/tmp")
            .join(format!("exchange-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "task_sync::exchange::tests::windows::process_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("ENGRAM_EXCHANGE_FIXTURE", mode)
            .env("ENGRAM_EXCHANGE_FIXTURE_ROOT", &self.0);
        command
    }
    fn check_released(&self) -> Result<(), String> {
        for name in ["child", "grandchild"] {
            let path = self.0.join(format!("{name}.lock"));
            if !path.exists() {
                return Err(format!("fixture descendant never started: {name}"));
            }
        }
        // Verify that the outer test's ProbeGate was released synchronously so
        // any descendant that escaped or survived job closure wakes from the
        // kernel file lock, records its survival, and exits cleanly. Terminated
        // job members fail CreateThread with STATUS_PROCESS_IS_TERMINATING and
        // never record survival.
        readiness::assert_post_close_probe_released(&self.0)?;
        let mut survivors = Vec::new();
        for name in ["child", "grandchild"] {
            while descendant_holds_lock(&self.0, name) {
                std::thread::yield_now();
            }
            let marker = readiness::survived_marker(&self.0, name);
            if marker.exists() || readiness::trace_recorded_survival(&self.0, name) {
                let detail = fs::read_to_string(&marker).unwrap_or_else(|_| "trace-only".into());
                survivors.push((name, detail));
            }
        }
        if let Some((first, detail)) = survivors.first() {
            return Err(format!("descendant survived job close: {first} ({detail})"));
        }
        Ok(())
    }
    fn assert_released(&self) {
        if let Err(error) = self.check_released() {
            panic!("{error}");
        }
    }
    fn git(&self, args: &[&str]) {
        let mut command = Command::new("git");
        command
            .current_dir(&self.0)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", self.0.join("global.config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        configuration::record_direct_launch();
        let output = policy::workload::output(&mut command);
        assert!(
            output.status.success(),
            "fixture Git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fn isolated_config_command_for(&self, test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env("ENGRAM_EXCHANGE_FIXTURE_ROOT", &self.0)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("xdg"))
            .env("GIT_CONFIG_GLOBAL", self.0.join("global.config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1");
        for name in [
            "GIT_CONFIG",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ] {
            command.env_remove(name);
        }
        command
    }
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn visit(root: &Path, path: &Path, entries: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                assert!(!metadata.file_type().is_symlink());
                if metadata.is_dir() {
                    visit(root, &path, entries);
                } else {
                    entries.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(path).unwrap(),
                    ));
                }
            }
        }
        let mut entries = Vec::new();
        visit(&self.0, &self.0, &mut entries);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }
}

#[test]
#[ignore = "subprocess entry; exercised by owned exchange tests"]
fn process_fixture() {
    readiness::process_fixture();
}

#[tokio::test]
async fn task_exchange_windows_custody_probe_detects_and_cleans_up_surviving_descendants() {
    struct ChildCleanup {
        child: Option<tokio::process::Child>,
        probe_gate: readiness::ProbeGate,
    }
    impl ChildCleanup {
        fn publish_probe(&mut self) {
            self.probe_gate.publish();
        }
    }
    impl Drop for ChildCleanup {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
            }
            self.probe_gate.publish_best_effort();
        }
    }
    let fixture = Fixture::new();
    let probe_gate = readiness::ProbeGate::hold(&fixture.0);
    let mut command = fixture.command("child");
    command
        .env("ENGRAM_EXCHANGE_READY_STDERR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command).spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = tokio::io::BufReader::new(child.stderr.take().unwrap());
    let mut guard = ChildCleanup {
        child: Some(child),
        probe_gate,
    };
    let expected_ready = format!("engram-ready:{}", fixture.0.display());
    // Wait on the grandchild's readiness line over the inherited stderr pipe
    // while competing directly against early child exit (reliable channel,
    // zero polling sleeps, unaffected by libtest stdout banners). On early
    // exit, dropping guard releases ProbeGate so any surviving grandchild exits
    // and closes stderr before the runtime tears down.
    let wait_ready = async {
        let mut line = String::new();
        loop {
            line.clear();
            let read = tokio::io::AsyncBufReadExt::read_line(&mut stderr, &mut line)
                .await
                .expect("read grandchild readiness from inherited stderr");
            if read == 0 {
                panic!("inherited stderr reached EOF before grandchild signaled readiness");
            }
            if line.trim_end_matches(['\r', '\n']) == expected_ready {
                return;
            }
        }
    };
    tokio::select! {
        biased;
        () = wait_ready => {}
        status = guard.child.as_mut().unwrap().wait() => {
            drop(guard);
            panic!("unconfined child exited before grandchild signaled readiness: {status:?}");
        }
    }
    assert!(descendant_holds_lock(&fixture.0, "grandchild"));
    guard.publish_probe();
    let error = tokio::task::spawn_blocking({
        let root = fixture.0.clone();
        move || Fixture(root).check_released()
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.contains("descendant survived job close"), "{error}");
    assert_eq!(
        fs::read_to_string(readiness::survived_marker(&fixture.0, "child")).unwrap(),
        "survived"
    );
    assert_eq!(
        fs::read_to_string(readiness::survived_marker(&fixture.0, "grandchild")).unwrap(),
        "survived"
    );
    let status = guard.child.take().unwrap().wait().await.unwrap();
    assert_eq!(status.code(), Some(99));
    // Verify inherited pipes reach EOF cleanly once surviving descendants exit.
    let mut out = Vec::new();
    let mut err = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut out)
        .await
        .unwrap();
    tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut err)
        .await
        .unwrap();
    assert!(!descendant_holds_lock(&fixture.0, "child"));
    assert!(!descendant_holds_lock(&fixture.0, "grandchild"));
}

#[tokio::test]
async fn task_exchange_windows_root_exit_probe_breaks_inherited_pipe_deadlock() {
    let fixture = Fixture::new();
    let cancel = Cancellation::default();
    // Simulate a broken root-exit reap so descendants survive holding inherited
    // stdout/stderr pipes; the early post-close probe inside execute_into must
    // let them exit, unblock pipe EOF, and surface survival via check_released.
    // Synchronize the missing-probe guard directly on the owned root process
    // handle becoming signaled in execute_into (no poll-count or timer heuristic).
    let root_path = fixture.0.clone();
    let missing_probe_guard = move || {
        !root_path.join(readiness::POST_CLOSE_PROBE).exists()
            || !readiness::probe_gate_is_released(&root_path)
    };
    let result = super::super::process::execute_without_root_exit_reap(
        fixture.command("root-exits"),
        RunLimits::default(),
        &cancel,
        Some(&missing_probe_guard),
    )
    .await;
    result.expect("root-exit path must publish early post-close probe and reach pipe EOF");
    let error = fixture.check_released().unwrap_err();
    assert!(error.contains("descendant survived job close"), "{error}");
    assert_eq!(
        fs::read_to_string(readiness::survived_marker(&fixture.0, "child")).unwrap(),
        "survived"
    );
    assert_eq!(
        fs::read_to_string(readiness::survived_marker(&fixture.0, "grandchild")).unwrap(),
        "survived"
    );
    assert!(!descendant_holds_lock(&fixture.0, "child"));
    assert!(!descendant_holds_lock(&fixture.0, "grandchild"));
}

#[tokio::test]
async fn task_exchange_windows_cancellation_kills_descendants_and_inherited_pipes() {
    let fixture = Fixture::new();
    let cancel = Cancellation::default();
    let limits = RunLimits::default();
    let command = fixture.command("block");
    let run = run_fixture(command, limits, &cancel);
    tokio::pin!(run);
    readiness::while_running(&fixture.0, run.as_mut())
        .await
        .unwrap();
    cancel.cancel();
    let result = run.await;
    readiness::finished(&fixture.0, &result);
    assert_eq!(result.unwrap_err(), RunError::Cancelled);
    fixture.assert_released();
}

#[tokio::test]
async fn task_exchange_windows_root_exit_and_output_failure_reap_helpers() {
    for mode in ["root-exits", "flood", "stderr-flood", "secret-error"] {
        let fixture = Fixture::new();
        let limits = RunLimits {
            stdout_bytes: 4096,
            stderr_bytes: 4096,
            ..RunLimits::default()
        };
        let cancel = Cancellation::default();
        let result = run_fixture(fixture.command(mode), limits, &cancel).await;
        readiness::finished(&fixture.0, &result);
        match mode {
            "root-exits" => {
                result.unwrap();
            }
            "flood" | "stderr-flood" => assert_eq!(result.unwrap_err(), RunError::OutputLimit),
            _ => {
                let error = result.unwrap_err();
                assert_eq!(error, RunError::Git);
                assert!(!error.to_string().contains("secret-token"));
            }
        }
        fixture.assert_released();
    }
}

#[tokio::test]
async fn task_exchange_windows_deadline_and_dropped_future_close_the_job() {
    let fixture = Fixture::new();
    let cancel = Cancellation::default();
    let limits = RunLimits::default();
    // The deadline falls once both descendants exist, whatever the host's speed.
    let both_held = |_: &[u8], _: &[u8]| readiness::descendant_holds_lock(&fixture.0, "grandchild");
    let output = super::super::process::execute_diagnostic(
        fixture.command("block"),
        limits,
        &cancel,
        Some(&both_held),
    )
    .await;
    assert_eq!(output.result.unwrap_err(), RunError::Deadline);
    fixture.assert_released();
    // The clock's own expiry, on a child that never ends, at any host speed.
    let fixture = Fixture::new();
    let short = RunLimits {
        deadline: Duration::from_millis(200),
        ..RunLimits::default()
    };
    let result = super::super::execute(fixture.command("block"), short, &cancel).await;
    assert_eq!(result.unwrap_err(), RunError::Deadline);
    let fixture = Fixture::new();
    let command = fixture.command("block");
    {
        let run = run_fixture(command, limits, &cancel);
        tokio::pin!(run);
        readiness::while_running(&fixture.0, run.as_mut())
            .await
            .unwrap();
    }
    fixture.assert_released();
    let missing = Command::new(fixture.0.join("absent.exe"));
    assert_eq!(
        super::super::execute(missing, limits, &cancel)
            .await
            .unwrap_err(),
        RunError::Spawn
    );
}

#[tokio::test]
async fn task_exchange_windows_cancelled_or_invalid_requests_create_no_process() {
    let fixture = Fixture::new();
    let cancel = Cancellation::default();
    cancel.cancel();
    let launches = super::super::test_support::LAUNCHES.with(std::cell::Cell::get);
    assert_eq!(
        super::super::execute(fixture.command("block"), RunLimits::default(), &cancel)
            .await
            .unwrap_err(),
        RunError::Cancelled
    );
    let limits = RunLimits {
        deadline: Duration::ZERO,
        ..RunLimits::default()
    };
    assert_eq!(
        super::super::execute(fixture.command("block"), limits, &Cancellation::default())
            .await
            .unwrap_err(),
        RunError::InvalidLimits
    );
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
    assert_eq!(
        super::super::test_support::LAUNCHES.with(std::cell::Cell::get),
        launches
    );
}

#[tokio::test]
async fn task_exchange_windows_config_capture_and_drift_never_run_unsupported_helpers() {
    configuration::run_groups().await;
}

#[tokio::test]
async fn task_exchange_service_refuses_read_only_and_opt_out_before_any_git_process() {
    let fixture = Fixture::new();
    let database = fixture.0.join("not-created/db.sqlite");
    let project = crate::ProjectId("exchange/service".into());
    let service = || {
        crate::LocalWorkService::new(
            database.clone(),
            project.clone(),
            "fixture".into(),
            crate::SessionId("fixture".into()),
            None,
        )
    };
    let selection = TargetSelection {
        repository: fixture.0.join("missing-repository"),
        remote: "origin".into(),
        reference: "refs/heads/main".into(),
    };
    let cancel = Cancellation::default();
    let error = service()
        .into_read_only()
        .run_task_sync_exchange(
            &selection,
            &ExchangeOperation::Observe,
            RunLimits::default(),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("read-only"));
    let error = service()
        .run_task_sync_exchange(
            &selection,
            &ExchangeOperation::Observe,
            RunLimits::default(),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not enabled"));
    assert!(!fixture.0.join("not-created").exists());
}

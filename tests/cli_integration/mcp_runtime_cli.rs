//! Real `engram mcp` stdio runtime coverage: bounded OS thread count across a
//! multi-call session and clean EOF shutdown (with and without phase tracing).

use crate::test_support;

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct Fixture {
    _owned: test_support::TempHome,
    root: PathBuf,
    home: PathBuf,
    project_file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let owned = test_support::temp_home().unwrap();
        let root = owned.path().join("repository");
        fs::create_dir(&root).unwrap();
        let project_file = root.join(".engram-project");
        fs::write(&project_file, "fixture/mcp-runtime\n").unwrap();
        let home = owned.path().join("engram-home");
        let fixture = Self {
            _owned: owned,
            root,
            home,
            project_file,
        };
        let init = fixture.base_command().arg("init").output().unwrap();
        assert!(
            init.status.success(),
            "engram init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        fixture
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        command
            .current_dir(&self.root)
            .env_remove("ENGRAM_ACTOR_ID")
            .env_remove("ENGRAM_SESSION_ID")
            .env_remove("ENGRAM_MCP_PHASE_TRACE")
            .arg("--home")
            .arg(&self.home)
            .arg("--project-file")
            .arg(&self.project_file);
        command
    }
}

struct McpProcess {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
}

/// Value passed in `TOKIO_WORKER_THREADS` to the `engram mcp` child. Tokio's
/// default multi-thread builder honours this override, while the explicit
/// bounded MCP builder ignores it, making a regression observable even on
/// low-CPU hosts.
const IGNORED_DEFAULT_WORKERS_ENV: usize = 32;

impl McpProcess {
    fn spawn(fixture: &Fixture, phase_trace: bool) -> Self {
        let mut command = fixture.base_command();
        command.env(
            "TOKIO_WORKER_THREADS",
            IGNORED_DEFAULT_WORKERS_ENV.to_string(),
        );
        if phase_trace {
            command.env("ENGRAM_MCP_PHASE_TRACE", "1");
        }
        let mut child = command
            .args([
                "mcp",
                "--actor-id",
                "runtime-actor",
                "--session-id",
                "runtime-session",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn engram mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut process = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(stdout),
        };
        process.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "mcp-runtime-cli", "version": "0" }
            }
        }));
        let init = process.reply(1);
        assert!(init.get("error").is_none(), "{init}");
        process.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        process
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("running mcp child").id()
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("open mcp stdin");
        writeln!(stdin, "{value}").expect("write json-rpc line");
        stdin.flush().expect("flush json-rpc line");
    }

    fn call(&mut self, id: u64, name: &str, arguments: &Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        self.reply(id)
    }

    fn reply_any(&mut self) -> Value {
        let mut line = String::new();
        let read = self
            .stdout
            .as_mut()
            .expect("open mcp stdout")
            .read_line(&mut line)
            .expect("read json-rpc line");
        assert!(read > 0, "engram mcp closed stdout before replying");
        serde_json::from_str(line.trim()).expect("valid json-rpc response")
    }

    fn reply(&mut self, id: u64) -> Value {
        let value = self.reply_any();
        assert_eq!(value["id"], id, "{value}");
        value
    }

    fn close_and_wait(mut self) -> std::process::Output {
        drop(self.stdin.take());
        drop(self.stdout.take());
        self.child
            .take()
            .expect("running mcp child")
            .wait_with_output()
            .expect("wait for engram mcp exit")
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "linux")]
fn process_thread_count(pid: u32) -> usize {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))
        .expect("read /proc/<pid>/status for live engram mcp process");
    let line = status
        .lines()
        .find(|line| line.starts_with("Threads:"))
        .expect("Threads field in /proc/<pid>/status");
    line.split_whitespace()
        .nth(1)
        .expect("Threads value")
        .parse()
        .expect("numeric thread count")
}

#[cfg(windows)]
fn process_thread_count(pid: u32) -> usize {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Process -Id {pid}).Threads.Count"),
        ])
        .output()
        .expect("query Windows thread count via PowerShell");
    assert!(
        output.status.success(),
        "Get-Process failed for pid {pid}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 thread count")
        .trim()
        .parse()
        .expect("numeric Windows thread count")
}

#[cfg(target_os = "macos")]
fn process_thread_count(pid: u32) -> usize {
    let output = Command::new("ps")
        .args(["-M", "-p", &pid.to_string()])
        .output()
        .expect("query macOS thread count via ps");
    assert!(
        output.status.success(),
        "ps -M failed for pid {pid}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 ps output")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
        .saturating_sub(1)
}

#[test]
fn mcp_stdio_bounds_live_thread_count_across_multi_call_session_and_exits_on_eof() {
    let fixture = Fixture::new();
    let mut mcp = McpProcess::spawn(&fixture, false);

    let added = mcp.call(2, "add", &json!({ "title": "Runtime thread bound" }));
    assert_ne!(added["result"]["isError"], true, "{added}");
    let work_ref = added["result"]["structuredContent"]["work"]["short_ref"]
        .as_str()
        .expect("short_ref")
        .to_owned();

    let noted = mcp.call(
        3,
        "note",
        &json!({ "work_ref": work_ref, "text": "multi-call stdio needle" }),
    );
    assert_ne!(noted["result"]["isError"], true, "{noted}");

    for (id, name, args) in [
        (4, "show", json!({ "work_ref": work_ref })),
        (5, "ls", json!({})),
        (6, "next", json!({ "peek": true })),
        (7, "search", json!({ "query": "multi-call stdio needle" })),
        (8, "ls", json!({ "search": "multi-call stdio needle" })),
    ] {
        let reply = mcp.call(id, name, &args);
        assert!(reply.get("error").is_none(), "{name}: {reply}");
        assert_ne!(reply["result"]["isError"], true, "{name}: {reply}");
        if name == "search" || id == 8 {
            assert!(reply.to_string().contains(&work_ref), "{name}: {reply}");
        }
    }

    // Exercise a pipelined burst of synchronous calls without waiting between
    // writes so repeated `block_in_place` handoffs prove the blocking pool cap
    // prevents thread growth before measuring live OS threads.
    let burst_ids = 9_u64..25_u64;
    for id in burst_ids.clone() {
        mcp.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "show", "arguments": { "work_ref": work_ref } }
        }));
    }
    let mut seen_burst = std::collections::HashSet::new();
    for _ in burst_ids.clone() {
        let reply = mcp.reply_any();
        let id = reply["id"].as_u64().expect("numeric burst reply id");
        assert!(
            burst_ids.contains(&id) && seen_burst.insert(id),
            "unexpected or duplicate burst reply {reply}"
        );
        assert!(reply.get("error").is_none(), "burst show {id}: {reply}");
        assert_ne!(reply["result"]["isError"], true, "burst show {id}: {reply}");
    }

    let pid = mcp.pid();
    let total_threads = process_thread_count(pid);
    let host_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    eprintln!(
        "measured engram mcp live threads (scheduler_workers=2, ignored_env={IGNORED_DEFAULT_WORKERS_ENV}): total={total_threads}, host_cpus={host_cpus}"
    );
    // Every `engram mcp` process has at least 4 live OS threads regardless of
    // blocking-pool keep-alive: initial main thread (joined on engram-cli),
    // enlarged-stack engram-cli thread, and 2 engram-mcp scheduler workers.
    assert!(
        (4..IGNORED_DEFAULT_WORKERS_ENV).contains(&total_threads),
        "expected live engram mcp thread count in 4..{IGNORED_DEFAULT_WORKERS_ENV} despite TOKIO_WORKER_THREADS={IGNORED_DEFAULT_WORKERS_ENV}, observed {total_threads} (host_cpus={host_cpus})"
    );
    if host_cpus >= 16 {
        assert!(
            total_threads < host_cpus,
            "engram mcp should stay well below host CPU count ({host_cpus}), observed {total_threads}"
        );
    }

    let output = mcp.close_and_wait();
    assert!(
        output.status.success(),
        "engram mcp failed on EOF: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Slow-operation warnings remain enabled on MCP stderr and may fire on
    // heavily loaded runners; assert no error or panic lines appeared.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let unexpected_stderr: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with("warning:"))
        .collect();
    assert!(
        unexpected_stderr.is_empty(),
        "unexpected stderr on clean MCP EOF: {stderr}"
    );
}

#[test]
fn mcp_stdio_phase_trace_exits_cleanly_on_eof() {
    let fixture = Fixture::new();
    let mut mcp = McpProcess::spawn(&fixture, true);

    let peek = mcp.call(2, "next", &json!({ "peek": true }));
    assert!(peek.get("error").is_none(), "{peek}");
    assert_ne!(peek["result"]["isError"], true, "{peek}");

    let output = mcp.close_and_wait();
    assert!(
        output.status.success(),
        "traced engram mcp failed on EOF: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Only stages emitted before `TracingTransport::close` drains the trace
    // writer are guaranteed visible before process exit; post-flush store-owner
    // drop ordering is covered by the explicitly drained unit test in
    // `phase_trace::tests::retained_store_owner_is_released_only_after_the_service_join`.
    let stderr = String::from_utf8_lossy(&output.stderr);
    for stage in [
        "input_ended",
        "transport_close_started",
        "transport_close_finished",
        "trace_flush_started",
    ] {
        assert!(
            stderr.contains(stage),
            "expected pre-flush shutdown stage {stage:?} in phase trace stderr: {stderr}"
        );
    }
}

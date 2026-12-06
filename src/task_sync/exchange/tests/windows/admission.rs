//! Exercise the real job wrapper's unsupported-capability path. This is not a
//! `TermAl` safeguard probe or a simulated successful Windows job assignment.

use super::*;
use process_wrap::tokio::ChildWrapper;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// A terminal child deliberately exposes no native process handle. It retains
/// the spawned process so the test can observe actual termination afterwards.
#[derive(Debug)]
struct OpaqueChild {
    _child: Arc<Mutex<tokio::process::Child>>,
    kill_called: Arc<AtomicBool>,
}

impl ChildWrapper for OpaqueChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self
    }
    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self
    }
    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self
    }
    fn start_kill(&mut self) -> std::io::Result<()> {
        self.kill_called.store(true, Ordering::Release);
        // Deliberately defer native termination. Immediate killing cannot
        // discriminate suspension from a process killed before Rust startup.
        Ok(())
    }
}

fn thread_suspend_counts_for_pid(pid: u32) -> Result<Vec<u32>, String> {
    // Query each thread's kernel suspend count directly via OpenThread +
    // SuspendThread + ResumeThread instead of sampling scheduler WaitReason.
    // CREATE_SUSPENDED sets the initial thread's suspend count to 1 before
    // CreateProcess returns, so SuspendThread atomically reports >= 1 and
    // ResumeThread restores the exact count without any scheduler-state race.
    let script = format!(
        r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class EngramThreadSuspendProbe {{
    private const uint THREAD_SUSPEND_RESUME = 0x0002;
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenThread(uint access, bool inherit, uint tid);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint SuspendThread(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint ResumeThread(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr handle);
    public static int Probe(uint tid) {{
        IntPtr handle = OpenThread(THREAD_SUSPEND_RESUME, false, tid);
        if (handle == IntPtr.Zero) return -Marshal.GetLastWin32Error();
        try {{
            uint prev = SuspendThread(handle);
            if (prev == uint.MaxValue) return -Marshal.GetLastWin32Error();
            if (ResumeThread(handle) == uint.MaxValue) return -Marshal.GetLastWin32Error();
            return unchecked((int)prev);
        }} finally {{
            CloseHandle(handle);
        }}
    }}
}}
"@
$threads = (Get-Process -Id {pid}).Threads
if (-not $threads -or $threads.Count -eq 0) {{ exit 2 }}
foreach ($thread in $threads) {{
    $count = [EngramThreadSuspendProbe]::Probe([uint32]$thread.Id)
    if ($count -lt 0) {{
        [Console]::Error.WriteLine("probe failed for tid $($thread.Id): win32=$($count * -1)")
        exit 3
    }}
    Write-Output $count
}}
"#
    );
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|error| format!("query Windows thread suspend counts for pid {pid}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to inspect thread suspend counts for pid {pid}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|error| format!("non-utf8 thread suspend counts for pid {pid}: {error}"))?;
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.parse::<u32>()
                .map_err(|error| format!("invalid suspend count {line:?} for pid {pid}: {error}"))
        })
        .collect()
}

#[tokio::test]
async fn task_exchange_windows_unsupported_controller_kills_suspended_child_before_code_runs() {
    let fixture = Fixture::new();
    let mut wrapped =
        crate::task_sync::exchange::process::confined_command(fixture.command("grandchild"));
    let mut observed = None;
    let kill_called = Arc::new(AtomicBool::new(false));
    let result = wrapped.spawn_with_child(|command| {
        let child = Arc::new(Mutex::new(command.spawn()?));
        observed = Some(child.clone());
        Ok(Box::new(OpaqueChild {
            _child: child,
            kill_called: kill_called.clone(),
        }))
    });
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
    assert!(kill_called.load(Ordering::Acquire));
    let child = observed.unwrap();
    let pid = child.lock().unwrap().id();
    // Verify each thread's kernel suspend count directly while the child
    // handle is held: CREATE_SUSPENDED leaves the initial thread at count >= 1.
    let counts = pid.map_or_else(
        || Err("suspended child had no pid".into()),
        thread_suspend_counts_for_pid,
    );
    let still_alive = child.lock().unwrap().try_wait().unwrap().is_none();
    let code_ran = fixture.0.join("grandchild.lock").exists();
    child.lock().unwrap().start_kill().unwrap();
    while child.lock().unwrap().try_wait().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(still_alive, "child exited before deferred kill");
    let counts = counts.unwrap_or_else(|error| panic!("{error}"));
    assert!(
        !counts.is_empty() && counts.iter().all(|&count| count >= 1),
        "expected every thread of pid {pid:?} to have suspend count >= 1, got {counts:?}"
    );
    assert_eq!(
        fs::read_dir(&fixture.0).unwrap().count(),
        0,
        "child code ran before unsupported-controller refusal"
    );
    assert!(
        !code_ran,
        "child wrote readiness lock while expected to stay suspended"
    );
}

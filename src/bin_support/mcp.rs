//! Shipped MCP process wiring, with explicit-home durable diagnostics.
use anyhow::{Context as _, Result};
use engram::{
    McpServer,
    diagnostics::{
        Correlation, Diagnostics, Event, Fault, Surface,
        mcp::{DiagnosticTransport, Observer},
    },
    phase_trace::{PhaseTrace, TracingTransport, wait_then_drop_store_owner},
};
use rmcp::{ServiceExt, transport::stdio};
use std::{path::Path, sync::Arc, time::Duration};

/// Bounded Tokio scheduler workers for a long-lived `engram mcp` process.
///
/// Two workers keep per-process thread and stack overhead independent of host
/// CPU count while bounded synchronous call admission and `block_in_place`
/// handoff keep transport I/O, cancellation, and searches responsive even when
/// admitted synchronous handlers block.
pub(crate) const RUNTIME_WORKER_THREADS: usize = 2;

/// Bounded Tokio blocking-pool threads for a long-lived `engram mcp` process.
///
/// Covers concurrent stdio I/O (stdin and stdout), at most one blocking search
/// worker, and `block_in_place` core handoffs for the two-call synchronous
/// admission cap without allowing pipelined bursts to grow toward Tokio's
/// 512-thread default.
pub(crate) const RUNTIME_MAX_BLOCKING_THREADS: usize = 8;

pub(crate) fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(RUNTIME_WORKER_THREADS)
        .max_blocking_threads(RUNTIME_MAX_BLOCKING_THREADS)
        .thread_name("engram-mcp")
        .enable_all()
        .build()
        .context("failed to build Engram MCP Tokio runtime")
}

pub(crate) fn run(server: McpServer, home: &Path, session: &str) -> Result<()> {
    build_runtime()?.block_on(serve(server, home, session))
}

async fn serve(server: McpServer, home: &Path, session: &str) -> Result<()> {
    let sink = Diagnostics::start(home, session, Surface::Mcp);
    let observer = Observer::new(sink.clone());
    let transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(stdio());
    let transport = server.close_on_eof(transport);
    let transport = DiagnosticTransport::new(transport, Arc::clone(&observer));
    let server = server.with_diagnostics(Arc::clone(&observer));
    let result = if let Some(trace) = PhaseTrace::from_env() {
        trace.observe_diagnostics(Arc::clone(&observer));
        let result = server
            .with_phase_trace(Some(Arc::clone(&trace)))
            .serve(TracingTransport::new(transport, Arc::clone(&trace)))
            .await;
        match result {
            Ok(server) => {
                let store_owner = server.service().shutdown_store_owner();
                let shutdown = server.service().clone();
                let waiting = async move {
                    let result = server.waiting().await;
                    shutdown.shutdown_workers().await;
                    result
                };
                let stopped = wait_then_drop_store_owner(&trace, store_owner, waiting).await;
                stopped
                    .map(|_| ())
                    .context("Engram MCP stdio server stopped with an error")
            }
            Err(error) => Err(error).context("failed to start Engram MCP stdio server"),
        }
    } else {
        match server.serve(transport).await {
            Ok(server) => {
                let shutdown = server.service().clone();
                let result = server.waiting().await;
                shutdown.shutdown_workers().await;
                result
                    .map(|_| ())
                    .context("Engram MCP stdio server stopped with an error")
            }
            Err(error) => Err(error).context("failed to start Engram MCP stdio server"),
        }
    };
    observer.finished();
    if result.is_err() {
        sink.emit(Event::failure(
            "shutdown",
            Correlation::default(),
            Duration::ZERO,
            Fault::transport_failed(),
        ));
    }
    let _ = observer.flush_at_exit(engram::diagnostics::EXIT_FLUSH);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    };

    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let mut released = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
            *released = true;
            self.0.1.notify_all();
        }
    }

    #[test]
    fn mcp_runtime_bounds_scheduler_workers_and_blocking_pool() {
        let runtime = build_runtime().expect("build MCP Tokio runtime");
        assert_eq!(runtime.metrics().num_workers(), 2);

        // Submit more concurrent blocking tasks than the blocking-pool cap
        // (32 > 8) and hold the first 8 until all 8 enter so a regression back
        // to Tokio's 512-thread default exceeds peak/distinct thread count 8.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let _release_on_unwind = ReleaseOnDrop(Arc::clone(&gate));

        runtime.block_on(async {
            let mut handles = Vec::with_capacity(32);
            for _ in 0..32 {
                let gate = Arc::clone(&gate);
                let in_flight = Arc::clone(&in_flight);
                let peak_in_flight = Arc::clone(&peak_in_flight);
                let threads = Arc::clone(&threads);
                let entered_tx = entered_tx.clone();
                handles.push(tokio::task::spawn_blocking(move || {
                    threads
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(std::thread::current().id());
                    let active = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                    peak_in_flight.fetch_max(active, Ordering::AcqRel);
                    let _ = entered_tx.send(());
                    let mut released = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
                    while !*released {
                        released = gate
                            .1
                            .wait(released)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    drop(released);
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                }));
            }
            drop(entered_tx);

            for _ in 0..8 {
                assert!(
                    entered_rx.recv().await.is_some(),
                    "expected all 8 blocking pool threads to start"
                );
            }

            {
                let mut released = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
                *released = true;
                gate.1.notify_all();
            }

            for handle in handles {
                handle.await.expect("blocking task joined");
            }
        });

        assert_eq!(peak_in_flight.load(Ordering::Acquire), 8);
        assert_eq!(
            threads.lock().unwrap_or_else(PoisonError::into_inner).len(),
            8
        );
    }
}

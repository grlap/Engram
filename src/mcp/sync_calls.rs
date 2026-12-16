//! Bounded async admission and shutdown barrier for synchronous MCP tool calls.
//!
//! At most two synchronous (non-search) calls run concurrently across all
//! clones of one `McpServer`. Excess calls wait asynchronously without
//! occupying Tokio scheduler workers, and cancellation while waiting prevents
//! the call from starting. On a multi-thread runtime, admitted synchronous
//! polling runs inside `tokio::task::block_in_place` so Tokio hands the
//! scheduler core off while synchronous work stays on the current stack; the
//! two-call admission cap bounds replacement-thread growth independently of
//! `RUNTIME_WORKER_THREADS` and avoids detached `spawn_blocking` writes.

use rmcp::model::CallToolResult;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::{RwLock, RwLockReadGuard};
use tokio_util::sync::CancellationToken;

/// Maximum concurrent synchronous (non-search) MCP tool calls per server.
pub(super) const MAX_CONCURRENT_SYNC_CALLS: u32 = 2;

#[derive(Debug)]
pub(super) struct SyncCalls {
    admission_closed: Arc<AtomicBool>,
    closed: CancellationToken,
    gate: RwLock<()>,
    #[cfg(test)]
    pub(super) wait_entered: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
}

impl Default for SyncCalls {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl SyncCalls {
    pub(super) fn new(admission_closed: Arc<AtomicBool>) -> Self {
        Self {
            admission_closed,
            closed: CancellationToken::new(),
            gate: RwLock::with_max_readers((), MAX_CONCURRENT_SYNC_CALLS),
            #[cfg(test)]
            wait_entered: std::sync::Mutex::new(None),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.admission_closed.load(Ordering::Acquire) || self.closed.is_cancelled()
    }
}

impl Drop for SyncCalls {
    fn drop(&mut self) {
        self.admission_closed.store(true, Ordering::Release);
        self.closed.cancel();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AdmissionRefusal {
    ShuttingDown,
    Cancelled,
}

impl AdmissionRefusal {
    /// Returns a structured tool error (`isError: true`) so `rmcp`'s EOF
    /// response drain can never deliver an unexecuted cancelled or
    /// shutdown-refused call as a success.
    pub(super) fn into_tool_result(self) -> CallToolResult {
        let (code, message) = match self {
            Self::ShuttingDown => ("server_shutting_down", "MCP server is shutting down"),
            Self::Cancelled => ("call_cancelled", "tool call was cancelled before execution"),
        };
        crate::diagnostics::mcp::typed_fault(crate::diagnostics::Fault::tool_error());
        CallToolResult::structured_error(serde_json::json!({
            "error": { "code": code, "message": message }
        }))
    }
}

#[cfg(test)]
struct NotifyOnPending<F> {
    inner: Pin<Box<F>>,
    notified: bool,
    sender: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

#[cfg(test)]
impl<F: Future> Future for NotifyOnPending<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.inner.as_mut().poll(cx) {
            Poll::Ready(output) => Poll::Ready(output),
            Poll::Pending => {
                if !this.notified {
                    this.notified = true;
                    if let Some(sender) = &this.sender {
                        let _ = sender.send(());
                    }
                }
                Poll::Pending
            }
        }
    }
}

impl SyncCalls {
    /// Admit one synchronous tool call, returning a guard held across its
    /// execution. Excess callers wait asynchronously; shutdown or request
    /// cancellation aborts waiting before any work begins.
    pub(super) async fn admit(
        &self,
        request_cancel: &CancellationToken,
    ) -> Result<RwLockReadGuard<'_, ()>, AdmissionRefusal> {
        if self.is_closed() {
            return Err(AdmissionRefusal::ShuttingDown);
        }
        if request_cancel.is_cancelled() {
            return Err(AdmissionRefusal::Cancelled);
        }
        let read = self.gate.read();
        #[cfg(test)]
        let read = NotifyOnPending {
            inner: Box::pin(read),
            notified: false,
            sender: self
                .wait_entered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        };
        let guard = tokio::select! {
            biased;
            () = self.closed.cancelled() => return Err(AdmissionRefusal::ShuttingDown),
            () = request_cancel.cancelled() => return Err(AdmissionRefusal::Cancelled),
            guard = read => guard,
        };
        // Re-check after acquiring the guard so a concurrent close or cancel
        // never allows a queued call to begin execution.
        if self.is_closed() {
            return Err(AdmissionRefusal::ShuttingDown);
        }
        if request_cancel.is_cancelled() {
            return Err(AdmissionRefusal::Cancelled);
        }
        Ok(guard)
    }

    /// Close admission immediately without waiting for active calls to finish.
    pub(super) fn close(&self) {
        self.admission_closed.store(true, Ordering::Release);
        self.closed.cancel();
    }

    /// Close admission and wait until every active synchronous call finishes.
    pub(super) async fn shutdown(&self) {
        self.close();
        let _drain = self.gate.write().await;
    }
}

/// Polls a synchronous router future inside `tokio::task::block_in_place` on
/// multi-thread runtimes, while remaining safe on `current_thread` runtimes.
pub(super) struct BlockInPlacePoll<F> {
    inner: F,
}

impl<F> BlockInPlacePoll<F> {
    pub(super) fn new(inner: F) -> Self {
        Self { inner }
    }
}

impl<F: Future + Unpin> Future for BlockInPlacePoll<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = &mut self.get_mut().inner;
        let multi_thread = tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        });
        if multi_thread {
            tokio::task::block_in_place(|| Pin::new(inner).poll(cx))
        } else {
            Pin::new(inner).poll(cx)
        }
    }
}

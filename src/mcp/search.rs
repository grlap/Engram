//! One bounded blocking search job, owned until joined even if its caller drops.
use super::McpServer;
use crate::storage::search_budget::Request;
use crate::verbs::PreparedRead;
use crate::work_service::PendingReadStore;
use crate::{AgentVerbs, VerbError};
use rmcp::model::CallToolResult;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

type Output = (
    Result<PreparedRead, VerbError>,
    Option<crate::phase_trace::Phases>,
);

#[derive(Debug)]
pub(super) struct Searches {
    admission_closed: Arc<AtomicBool>,
    closed: CancellationToken,
    job: Mutex<Option<JoinHandle<Output>>>,
    #[cfg(test)]
    pub(super) pause:
        std::sync::Mutex<Option<std::sync::Arc<crate::storage::search_budget::TestPause>>>,
}

impl Default for Searches {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl Drop for Searches {
    fn drop(&mut self) {
        self.admission_closed.store(true, Ordering::Release);
        self.closed.cancel();
    }
}

impl Searches {
    pub(super) fn new(admission_closed: Arc<AtomicBool>) -> Self {
        Self {
            admission_closed,
            closed: CancellationToken::new(),
            job: Mutex::new(None),
            #[cfg(test)]
            pause: std::sync::Mutex::new(None),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.admission_closed.load(Ordering::Acquire) || self.closed.is_cancelled()
    }

    pub(super) fn close(&self) {
        self.admission_closed.store(true, Ordering::Release);
        self.closed.cancel();
    }

    pub(super) async fn shutdown(&self) {
        self.close();
        let mut job = self.job.lock().await;
        if let Some(job) = job.take() {
            let _ = job.await;
        }
    }
}

fn refusal(code: &'static str, message: &'static str) -> CallToolResult {
    crate::diagnostics::mcp::typed_fault(crate::diagnostics::Fault::tool_error());
    CallToolResult::structured_error(serde_json::json!({
        "error": { "code": code, "message": message }
    }))
}

impl McpServer {
    pub(super) async fn blocking_search(
        &self,
        request_cancel: CancellationToken,
        read: impl FnOnce(AgentVerbs) -> Result<PreparedRead, VerbError> + Send + 'static,
    ) -> CallToolResult {
        if self.searches.is_closed() {
            return refusal("search_cancelled", "MCP server is shutting down");
        }
        let Ok(mut slot) = self.searches.job.try_lock() else {
            return refusal(
                "search_busy",
                "another search is still running in this MCP server",
            );
        };
        if slot.as_ref().is_some_and(|job| !job.is_finished()) {
            return refusal(
                "search_busy",
                "another search is still running in this MCP server",
            );
        }
        // A dropped request leaves its handle here. Reap it before reusing the slot.
        if let Some(previous) = slot.take() {
            let _ = previous.await;
        }
        if self.searches.is_closed() {
            return refusal("search_cancelled", "MCP server is shutting down");
        }
        let cancel = self.searches.closed.child_token();
        if self.searches.is_closed() {
            return refusal("search_cancelled", "MCP server is shutting down");
        }
        if request_cancel.is_cancelled() {
            cancel.cancel();
        }
        let _cancel_on_drop = cancel.clone().drop_guard();
        let request = Request::new(cancel.clone());
        #[cfg(test)]
        let request = request.with_pause(self.searches.pause.lock().unwrap().clone());
        let work_service = Arc::clone(&self.work_service);
        // End the snapshot in the worker, but keep its clean handle out of
        // the shared idle slot until we also accept the prepared receipt.
        let pending = Arc::new(PendingReadStore::default());
        let worker_store = Arc::clone(&pending);
        let verbs = self.verbs();
        let diagnostic = crate::diagnostics::transaction::current();
        let traced = crate::phase_trace::active();
        *slot = Some(tokio::task::spawn_blocking(move || {
            let _diagnostic = diagnostic.map(crate::diagnostics::transaction::Scope::enter);
            // Keep the read-connection scope outside `Request::run` (under the
            // same elapsed-budget deadline) so a final cancellation or budget
            // refusal taints and discards the connection rather than parking it.
            let run = || {
                let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
                    request.remaining_allowance(),
                );
                work_service.pending_search_result(&worker_store, || request.run(|| read(verbs)))
            };
            if traced {
                let (output, phases) = crate::phase_trace::capture(run);
                (output, Some(phases))
            } else {
                (run(), None)
            }
        }));
        let job = slot.as_mut().expect("search handle was installed");
        let joined = tokio::select! {
            joined = &mut *job => joined,
            () = request_cancel.cancelled() => {
                cancel.cancel();
                job.await
            }
        };
        *slot = None;
        match joined {
            Ok((output, phases)) => {
                if let Some(phases) = phases {
                    crate::phase_trace::merge(phases);
                }
                self.finish_search(output, &request_cancel, &pending)
            }
            Err(_) => refusal(
                "search_worker_failed",
                "search worker failed; no partial result is returned",
            ),
        }
    }

    fn finish_search(
        &self,
        output: Result<PreparedRead, VerbError>,
        request_cancel: &CancellationToken,
        pending: &PendingReadStore,
    ) -> CallToolResult {
        // Cancellation may have won the select after the worker's final
        // check. Discard its prepared warning along with the cancelled reply.
        self.verb(output.and_then(|read| {
            if request_cancel.is_cancelled() {
                return Err(crate::StoreError::SearchCancelled.into());
            }
            let receipt = read.finish(&self.work_service);
            self.work_service.accept_search_store(pending);
            Ok(receipt)
        }))
    }
}

#[cfg(test)]
mod tests;

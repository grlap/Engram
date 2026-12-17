//! MCP stdio surface for work tools, task-sync settings and public skills.

mod action_fields;
mod arguments;
#[cfg(test)]
mod assessment_tests;
mod parameters;
#[cfg(test)]
pub(crate) mod prose_sweep;
mod read_only;
mod search;
mod skills;
pub(crate) use skills::is_skills_request;
mod sync_calls;
#[cfg(test)]
mod tests;
mod tools;

use crate::{AgentVerbs, LocalWorkService, ProjectId, Receipt, SessionId, VerbError};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CustomRequest, CustomResult,
        DiscoverResult, ExtensionCapabilities, ListResourceTemplatesResult, ListResourcesResult,
        PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    },
    service::RequestContext,
    tool_handler,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Immutable host context asserted for one MCP connection.
#[derive(Clone, Debug)]
pub struct McpServer {
    actor_id: String,
    session_id: SessionId,
    work_service: Arc<LocalWorkService>,
    tool_router: ToolRouter<Self>,
    /// Fixed at construction: only the read words, in their reading forms.
    read_only: bool,
    /// The opt-in phase trace, when enabled at server start.
    phase_trace: Option<Arc<crate::phase_trace::PhaseTrace>>,
    diagnostics: Option<Arc<crate::diagnostics::mcp::Observer>>,
    admission_closed: Arc<AtomicBool>,
    searches: Arc<search::Searches>,
    sync_calls: Arc<sync_calls::SyncCalls>,
    #[cfg(test)]
    skill_package: Option<Arc<skills::SkillPackage>>,
}

impl McpServer {
    /// Creates an MCP service with optional host-asserted actor attribution
    /// context. The context never participates in actor/session authority.
    #[must_use]
    pub fn new_with_actor_context(
        database: PathBuf,
        project_id: ProjectId,
        actor_id: String,
        session_id: SessionId,
        source_skill: Option<String>,
        actor_context: Option<String>,
    ) -> Self {
        Self::with_mode(
            database,
            project_id,
            actor_id,
            session_id,
            source_skill,
            actor_context,
            false,
        )
    }

    /// The same server in read-only mode: it lists only the read words and
    /// refuses any other call, and any writing form of a read word, as an
    /// MCP tool error with a stable code. Its service never opens the store
    /// for writing.
    #[must_use]
    pub fn new_read_only_with_actor_context(
        database: PathBuf,
        project_id: ProjectId,
        actor_id: String,
        session_id: SessionId,
        source_skill: Option<String>,
        actor_context: Option<String>,
    ) -> Self {
        Self::with_mode(
            database,
            project_id,
            actor_id,
            session_id,
            source_skill,
            actor_context,
            true,
        )
    }

    fn with_mode(
        database: PathBuf,
        project_id: ProjectId,
        actor_id: String,
        session_id: SessionId,
        source_skill: Option<String>,
        actor_context: Option<String>,
        read_only: bool,
    ) -> Self {
        // Capture before this long-lived server can outlive an executable install.
        let _ = crate::build_identity::current();
        let service = LocalWorkService::new_with_attribution(
            database,
            project_id,
            actor_id.clone(),
            session_id.clone(),
            source_skill,
            actor_context,
            crate::WorkAttributionDefaults::default(),
        )
        .with_idle_read_cache();
        let work_service = Arc::new(if read_only {
            service.into_read_only()
        } else {
            service
        });
        let mut tool_router = Self::agent_tool_router();
        if read_only {
            // Every route the router holds, so a tool added later is
            // refused unless it is made a read word here.
            for tool in tool_router.list_all() {
                if !read_only::READ_TOOLS.contains(&tool.name.as_ref()) {
                    tool_router.remove_route(&tool.name);
                }
            }
        }
        let admission_closed = Arc::new(AtomicBool::new(false));
        Self {
            actor_id,
            session_id,
            work_service,
            tool_router,
            read_only,
            phase_trace: None,
            diagnostics: None,
            searches: Arc::new(search::Searches::new(Arc::clone(&admission_closed))),
            sync_calls: Arc::new(sync_calls::SyncCalls::new(Arc::clone(&admission_closed))),
            admission_closed,
            #[cfg(test)]
            skill_package: None,
        }
    }

    /// The same server, recording each tool call's phases into `trace`.
    #[must_use]
    pub fn with_phase_trace(mut self, trace: Option<Arc<crate::phase_trace::PhaseTrace>>) -> Self {
        self.phase_trace = trace;
        self
    }

    /// Enables the bounded durable observer for this explicitly configured process.
    #[must_use]
    pub fn with_diagnostics(mut self, observer: Arc<crate::diagnostics::mcp::Observer>) -> Self {
        self.diagnostics = Some(observer);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_advisory_read_pause(
        mut self,
        pause: crate::work_service::AdvisoryReadPause,
    ) -> Self {
        Arc::get_mut(&mut self.work_service)
            .expect("advisory read pause must be installed before sharing McpServer")
            .set_advisory_read_pause(pause);
        self
    }

    /// Retains the service's cached store until the MCP loop has joined.
    #[must_use]
    pub fn shutdown_store_owner(&self) -> Arc<LocalWorkService> {
        Arc::clone(&self.work_service)
    }

    /// Wraps a server transport so input EOF closes synchronous-call and
    /// search admission immediately without retaining the store owner.
    #[must_use]
    pub fn close_on_eof<T>(&self, transport: T) -> EofCloseTransport<T> {
        EofCloseTransport {
            inner: transport,
            admission_closed: Arc::clone(&self.admission_closed),
            sync_calls: Arc::clone(&self.sync_calls),
            searches: Arc::clone(&self.searches),
        }
    }

    /// Close synchronous call and search admission and join all active work
    /// before releasing the shared store owner.
    pub async fn shutdown_workers(&self) {
        self.admission_closed.store(true, Ordering::Release);
        tokio::join!(self.sync_calls.shutdown(), self.searches.shutdown());
    }

    /// One tool call: the read-only admission, then the routed tool.
    async fn call_tool_untraced(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // The read-only mode decides on the raw call, before any tool runs.
        if self.read_only
            && let Err(restriction) = read_only::admit(&request.name, request.arguments.as_ref())
        {
            return Ok(CallToolResult::structured_error(read_only::refusal(
                &request.name,
                restriction,
            ))
            .into());
        }
        if let Some(refusal) = action_fields::refusal(&request.name, request.arguments.as_ref()) {
            return Ok(refusal.into());
        }
        if is_blocking_search_call(&request) {
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        let _guard = match self.sync_calls.admit(&context.ct).await {
            Ok(guard) => guard,
            Err(refusal) => return Ok(refusal.into_tool_result().into()),
        };
        let call = Box::pin(
            self.tool_router
                .call(ToolCallContext::new(self, request, context)),
        );
        sync_calls::BlockInPlacePoll::new(call).await
    }

    fn verb(&self, outcome: Result<Receipt, VerbError>) -> CallToolResult {
        if let Err(error) = &outcome {
            crate::diagnostics::mcp::typed_fault(crate::diagnostics::Fault::mcp_verb(error));
        }
        tools::verb(outcome, &self.verbs())
    }

    fn verbs(&self) -> AgentVerbs {
        AgentVerbs::with_shared_service(
            Arc::clone(&self.work_service),
            self.actor_id.clone(),
            self.session_id.clone(),
        )
        .with_mcp_argument_names()
    }

    #[cfg_attr(
        not(test),
        allow(
            clippy::unused_self,
            reason = "transport tests supply synthetic packages"
        )
    )]
    fn skills_for(&self, context: &RequestContext<RoleServer>) -> Option<&skills::SkillPackage> {
        if !skills::supports_skills(&context.meta) {
            return None;
        }
        #[cfg(test)]
        if let Some(package) = self.skill_package.as_deref() {
            return Some(package);
        }
        skills::published()
    }
}

/// What `initialize` tells an ordinary connection.
const INSTRUCTIONS: &str = "Fourteen words: next, ls, show, add, claim, update, gate, evaluate, note, done, handoff, remember, memories, forget (plus search). add needs only a title; claim before execution; evaluate records attributed acceptance verdicts that an evaluated project policy consumes at done; note accepts project-bound non-holders on open/blocked work without granting execution authority; completed note/gate append late evidence without reopening; remember stores attributed project notes; memories is their source of truth; forget tombstones rather than erases. Every answer a word gives ends with reminders and runnable next commands; arguments a word's input schema rejects (an undeclared field, a wrong type, an unknown action) are refused before the word runs, as a text-only tool error that names the field and describes the problem. Keyless same-holder claim calls renew without shortening expiry. A restored completed gate always appends: inspect show before repeating an uncertain call. Other identical calls retain exact retry semantics. task_sync_settings is a separate host-local configuration tool outside the work words: status reads without creating a store; enable requires user_instruction quoting the user's explicit request; disable needs no quote.";

#[allow(
    clippy::unused_async_trait_impl,
    reason = "the rmcp handler macro emits required async trait methods"
)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> rmcp::model::ServerInfo {
        rmcp::model::ServerInfo::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new("engram", "0.1.0"))
        .with_instructions(if self.read_only {
            read_only::INSTRUCTIONS.to_string()
        } else {
            INSTRUCTIONS.to_string()
        })
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        let mut info = self.get_info();
        if self.skills_for(&context).is_some() {
            let mut extensions = ExtensionCapabilities::new();
            extensions.insert(skills::EXTENSION.into(), serde_json::Map::new());
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_extensions_with(extensions)
                .build();
        }
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            info,
        ))
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        self.skills_for(&context)
            .ok_or_else(|| skills::method_not_found(&request.method))?
            .request(&request)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let Some(package) = self.skills_for(&context) else {
            return Ok(ListResourcesResult::default());
        };
        skills::check_resource_list_params(request.as_ref())?;
        Ok(package.list_resources())
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        if self.skills_for(&context).is_none() {
            return Ok(ListResourceTemplatesResult::default());
        }
        skills::check_resource_list_params(request.as_ref())?;
        Ok(skills::empty_resource_templates())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        Ok(self
            .skills_for(&context)
            .ok_or_else(|| skills::method_not_found("resources/read"))?
            .read(&request.uri)?
            .into())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // One warning per tool call, its reads and response included; its
        // write transactions and store opens name their own waits.
        let _warning = crate::operation_time::Warning::start(tool_operation(&request.name));
        if let Some(observer) = &self.diagnostics {
            let ticket = observer.started(&context, &request.name);
            let transaction_context = observer
                .transaction_context(ticket, self.work_service.diagnostic_store_fingerprint());
            let (result, fault) = crate::diagnostics::transaction::scoped(
                transaction_context,
                crate::diagnostics::mcp::scoped(self.call_tool_traced(request, context)),
            )
            .await;
            let fault = fault.or_else(|| match &result {
                Err(_) => Some(crate::diagnostics::Fault::rpc_error()),
                Ok(CallToolResponse::Complete(response)) if response.is_error == Some(true) => {
                    Some(crate::diagnostics::Fault::tool_error())
                }
                Ok(_) => None,
            });
            observer.settled(ticket, fault);
            return result;
        }
        self.call_tool_traced(request, context).await
    }
}

impl McpServer {
    async fn call_tool_traced(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(trace) = self.phase_trace.as_ref() else {
            return self.call_tool_untraced(request, context).await;
        };
        let tool = request.name.to_string();
        let ticket = trace.handler_started(&context.id, &tool, || context.ct.is_cancelled());
        let started = std::time::Instant::now();
        let (result, phases) =
            crate::phase_trace::scoped(self.call_tool_untraced(request, context)).await;
        trace.handler_settled(ticket, &tool, started.elapsed(), &phases);
        result
    }
}

/// Transport wrapper that closes synchronous-call and search admission as soon
/// as input reaches EOF (`receive()` returns `None`), before `rmcp` drains
/// in-flight handler responses. Holds only admission handles, never the store
/// owner.
pub struct EofCloseTransport<T> {
    inner: T,
    admission_closed: Arc<AtomicBool>,
    sync_calls: Arc<sync_calls::SyncCalls>,
    searches: Arc<search::Searches>,
}

impl<T: rmcp::transport::Transport<RoleServer>> rmcp::transport::Transport<RoleServer>
    for EofCloseTransport<T>
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleServer>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    fn receive(
        &mut self,
    ) -> impl std::future::Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleServer>>> + Send
    {
        let admission_closed = Arc::clone(&self.admission_closed);
        let sync_calls = Arc::clone(&self.sync_calls);
        let searches = Arc::clone(&self.searches);
        let receiving = self.inner.receive();
        async move {
            let message = receiving.await;
            if message.is_none() {
                // Publish one lock-free closed state visible to both
                // synchronous-call and search admission before waking any
                // waiters or cancelling tokens.
                admission_closed.store(true, Ordering::Release);
                sync_calls.close();
                searches.close();
            }
            message
        }
    }

    fn close(&mut self) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Returns true when the tool call routes to the dedicated blocking search
/// worker (`search`, or `ls` with a string `search` filter). Ordinary `ls`
/// (including `search: null`) and all other tools are synchronous calls gated
/// by `SyncCalls`.
fn is_blocking_search_call(request: &CallToolRequestParams) -> bool {
    match request.name.as_ref() {
        "search" => true,
        "ls" => request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("search"))
            .is_some_and(serde_json::Value::is_string),
        _ => false,
    }
}

/// The fixed name a tool call's slow-operation warning carries. Warnings name
/// operations by fixed text, never by caller-supplied text.
fn tool_operation(name: &str) -> &'static str {
    match name {
        "next" => "MCP next",
        "ls" => "MCP ls",
        "show" => "MCP show",
        "add" => "MCP add",
        "claim" => "MCP claim",
        "update" => "MCP update",
        "gate" => "MCP gate",
        "evaluate" => "MCP evaluate",
        "note" => "MCP note",
        "done" => "MCP done",
        "handoff" => "MCP handoff",
        "remember" => "MCP remember",
        "memories" => "MCP memories",
        "forget" => "MCP forget",
        "search" => "MCP search",
        "task_sync_settings" => "MCP task_sync_settings",
        _ => "MCP tool call",
    }
}

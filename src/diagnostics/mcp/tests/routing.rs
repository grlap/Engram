use super::*;
use crate::{McpServer, ProjectId, SessionId};
use rmcp::ServiceExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

async fn line(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: &serde_json::Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn routed(server: McpServer, observer: Arc<Observer>) -> Vec<String> {
    let (client, server_io) = tokio::io::duplex(1 << 16);
    let transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(tokio::io::split(server_io));
    let transport = DiagnosticTransport::new(transport, Arc::clone(&observer));
    let serving = tokio::spawn(async move {
        server
            .serve(transport)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client);
    let mut reader = tokio::io::BufReader::new(reader).lines();
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"diagnostics-test","version":"0"}}})).await;
    let _initialized = reader.next_line().await.unwrap().unwrap();
    line(
        &mut writer,
        &serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    let mut replies = Vec::new();
    for (id, name, arguments) in [
        (2, "show", serde_json::json!({"work_ref":"PRIVATE-missing"})),
        (
            3,
            "next",
            serde_json::json!({"PRIVATE-unknown-field":"PRIVATE-argument"}),
        ),
        (4, "PRIVATE-unknown-word", serde_json::json!({})),
        (5, "note", serde_json::json!({"text":" \t "})),
    ] {
        line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})).await;
        replies.push(reader.next_line().await.unwrap().unwrap());
    }
    writer.shutdown().await.unwrap();
    serving.await.unwrap();
    observer.finished();
    replies
}

#[tokio::test]
async fn actual_mcp_routing_errors_keep_response_bytes_and_typed_faults() {
    let home = crate::test_support::temp_home().unwrap();
    let database = home.path().join("store.sqlite3");
    let _ = crate::SqliteStore::open(&database).unwrap();
    let sink = Diagnostics::start(home.path(), "session-11296", Surface::Mcp);
    let make = || {
        McpServer::new_with_actor_context(
            database.clone(),
            ProjectId("diagnostics-mcp".into()),
            "PRIVATE-actor".into(),
            SessionId("session-11296".into()),
            None,
            Some("PRIVATE-context".into()),
        )
    };
    let baseline_observer = Observer::new(sink.clone());
    let baseline = routed(make(), baseline_observer).await;
    let observer = Observer::new(sink.clone());
    let candidate = routed(make().with_diagnostics(Arc::clone(&observer)), observer).await;
    assert_eq!(baseline, candidate);
    let reply = candidate
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|reply| reply["id"] == 5)
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    let client_code = &reply["result"]["structuredContent"]["error"]["code"];
    assert_eq!(client_code, "work_invalid");
    drain(&sink);
    let rows = records(home.path());
    let failures = rows
        .iter()
        .filter(|row| {
            row["event"]["operation"] == "note"
                && row["event"]["request_id"] == 5
                && row["event"]["kind"] == "failure"
        })
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(&failures[0]["event"]["code"], client_code);
    assert!(failures[0]["event"]["request_seq"].as_u64().is_some());
    assert!(rows.iter().any(|row| row["event"]["operation"] == "show"));
    assert!(rows.iter().any(|row| row["event"]["code"] == "rpc_error"));
    assert!(!serde_json::to_string(&rows).unwrap().contains("PRIVATE"));
}

#[tokio::test]
async fn actual_rmcp_cancellation_releases_slots_and_quarantine_overflow_fails_closed() {
    use rmcp::{
        RoleServer, ServerHandler,
        model::{CallToolRequestParams, CallToolResponse, ErrorData},
        service::RequestContext,
    };
    #[derive(Clone)]
    struct Cancellable {
        observer: Arc<Observer>,
        started: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
        settled: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    }
    impl ServerHandler for Cancellable {
        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            // Take ownership of both oneshots before tracing/awaiting so an
            // early panic or future drop disconnects the test instead of hanging.
            let is_note = request.name.as_ref() == "note";
            let started = is_note
                .then(|| self.started.lock().unwrap().take())
                .flatten();
            let settled = is_note
                .then(|| self.settled.lock().unwrap().take())
                .flatten();
            let ticket = self.observer.started(&context, &request.name);
            if is_note {
                if let Some(started) = started {
                    let _ = started.send(());
                }
                context.ct.cancelled().await;
            }
            self.observer.settled(ticket, Some(Fault::tool_error()));
            if let Some(settled) = settled {
                let _ = settled.send(());
            }
            Err(ErrorData::invalid_request("test response", None))
        }
    }
    let home = crate::test_support::temp_home().unwrap();
    let sink = Diagnostics::start(home.path(), "session-1", Surface::Mcp);
    let observer = Observer::new(sink.clone());
    let started_slot = Arc::new(std::sync::Mutex::new(None));
    let settled_slot = Arc::new(std::sync::Mutex::new(None));
    let server = Cancellable {
        observer: Arc::clone(&observer),
        started: Arc::clone(&started_slot),
        settled: Arc::clone(&settled_slot),
    };
    let (client, server_io) = tokio::io::duplex(1 << 16);
    let transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(tokio::io::split(server_io));
    let transport = DiagnosticTransport::new(transport, Arc::clone(&observer));
    let serving = tokio::spawn(async move {
        server
            .serve(transport)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client);
    let mut reader = tokio::io::BufReader::new(reader).lines();
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}})).await;
    reader.next_line().await.unwrap().unwrap();
    line(
        &mut writer,
        &serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    for id in 2..=(2 + crate::diagnostics::QUEUE_CAPACITY) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
        *started_slot.lock().unwrap() = Some(started_tx);
        *settled_slot.lock().unwrap() = Some(settled_tx);
        line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"note","arguments":{}}})).await;
        started_rx
            .await
            .expect("note handler started before exiting");
        line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})).await;
        settled_rx
            .await
            .expect("note handler settled after cancellation");
        assert_eq!(
            observer
                .state
                .lock()
                .unwrap()
                .pending
                .iter()
                .flatten()
                .count(),
            0
        );
        drain(&sink);
    }
    // rmcp drops cancelled responses instead of calling the transport's send.
    // Even a settled handler may have an old response in rmcp's queue.
    // Quarantine overflow sacrifices precision, never capacity or fault capture.
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"show","arguments":{}}})).await;
    let reply: serde_json::Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], 2);
    assert_eq!(
        observer
            .state
            .lock()
            .unwrap()
            .pending
            .iter()
            .flatten()
            .count(),
        0
    );
    writer.shutdown().await.unwrap();
    serving.await.unwrap();
    observer.finished();
    drain(&sink);
    let rows = records(home.path());
    assert_eq!(
        rows.iter()
            .filter(|row| row["event"]["code"] == "cancel_requested")
            .count(),
        crate::diagnostics::QUEUE_CAPACITY + 1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row["event"]["code"] == "incomplete")
            .count(),
        0
    );
    let reused = rows
        .iter()
        .find(|row| row["event"]["code"] == "tool_error" && row["event"]["operation"] == "show")
        .unwrap();
    assert_eq!(reused["event"]["request_id"], 2);
    assert!(reused["event"]["request_seq"].is_null());
    assert_eq!(
        reused["event"]["uncorrelated_reason"],
        "quarantine_overflow"
    );
    assert_eq!(rows.last().unwrap()["loss"]["tracking"], 1);
    assert_eq!(rows.last().unwrap()["loss"]["quarantine_overflow"], 1);
}

#[tokio::test]
async fn actual_rmcp_old_cancelled_response_first_never_claims_replacement() {
    ambiguous_order(true).await;
}

#[tokio::test]
async fn actual_rmcp_duplicate_handler_first_never_claims_original() {
    ambiguous_order(false).await;
}

async fn ambiguous_order(cancel_old: bool) {
    use rmcp::{
        RoleServer, ServerHandler,
        model::{CallToolRequestParams, CallToolResponse, ErrorData},
        service::RequestContext,
    };
    type OneshotSlot<T> = Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<T>>>>;
    #[derive(Clone)]
    struct Delayed {
        observer: Arc<Observer>,
        old_received: OneshotSlot<()>,
        old_settled: OneshotSlot<(bool, Option<u64>)>,
        new_received: OneshotSlot<()>,
        new_settled: OneshotSlot<Option<u64>>,
        old: Arc<tokio::sync::Semaphore>,
        old_return: Arc<tokio::sync::Semaphore>,
        new: Arc<tokio::sync::Semaphore>,
    }
    impl ServerHandler for Delayed {
        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            if request.name.as_ref() == "note" {
                let settled = self.old_settled.lock().unwrap().take().unwrap();
                self.old_received
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
                self.old.acquire().await.unwrap().forget();
                let cancelled = context.ct.is_cancelled();
                let ticket = self.observer.started(&context, &request.name);
                let seq = ticket.0;
                self.observer.settled(ticket, Some(Fault::tool_error()));
                settled.send((cancelled, seq)).unwrap();
                self.old_return.acquire().await.unwrap().forget();
            } else {
                let settled = self.new_settled.lock().unwrap().take().unwrap();
                self.new_received
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
                self.new.acquire().await.unwrap().forget();
                let ticket = self.observer.started(&context, &request.name);
                let seq = ticket.0;
                self.observer.settled(ticket, Some(Fault::tool_error()));
                settled.send(seq).unwrap();
            }
            Err(ErrorData::invalid_request(request.name, None))
        }
    }
    let home = crate::test_support::temp_home().unwrap();
    let sink = Diagnostics::start(home.path(), "session-1", Surface::Mcp);
    let observer = Observer::new(sink.clone());
    let (old_received_tx, old_received_rx) = tokio::sync::oneshot::channel();
    let (old_settled_tx, old_settled_rx) = tokio::sync::oneshot::channel();
    let (new_received_tx, new_received_rx) = tokio::sync::oneshot::channel();
    let (new_settled_tx, new_settled_rx) = tokio::sync::oneshot::channel();
    let old = Arc::new(tokio::sync::Semaphore::new(0));
    let old_return = Arc::new(tokio::sync::Semaphore::new(0));
    let new = Arc::new(tokio::sync::Semaphore::new(0));
    let server = Delayed {
        observer: Arc::clone(&observer),
        old_received: Arc::new(std::sync::Mutex::new(Some(old_received_tx))),
        old_settled: Arc::new(std::sync::Mutex::new(Some(old_settled_tx))),
        new_received: Arc::new(std::sync::Mutex::new(Some(new_received_tx))),
        new_settled: Arc::new(std::sync::Mutex::new(Some(new_settled_tx))),
        old: Arc::clone(&old),
        old_return: Arc::clone(&old_return),
        new: Arc::clone(&new),
    };
    let (client, server_io) = tokio::io::duplex(1 << 16);
    let transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(tokio::io::split(server_io));
    let transport_observer = Arc::clone(&observer);
    let serving = tokio::spawn(async move {
        server
            .serve(DiagnosticTransport::new(transport, transport_observer))
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (reader, mut writer) = tokio::io::split(client);
    let mut reader = tokio::io::BufReader::new(reader).lines();
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}})).await;
    reader.next_line().await.unwrap().unwrap();
    line(
        &mut writer,
        &serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"note","arguments":{}}})).await;
    old_received_rx.await.unwrap();
    if cancel_old {
        line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}})).await;
    }
    line(&mut writer, &serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"show","arguments":{}}})).await;
    new_received_rx.await.unwrap();
    assert_eq!(observer.state.lock().unwrap().active, 0);
    let mut old_settled_rx = Some(old_settled_rx);
    let mut new_settled_rx = Some(new_settled_rx);
    if cancel_old {
        // A returns while B is still blocked. rmcp forwards A under their
        // shared ID and cancels B's token; diagnostics must not attribute it to B.
        old.add_permits(1);
        assert_eq!(
            old_settled_rx.take().unwrap().await.unwrap(),
            (cancel_old, None)
        );
        old_return.add_permits(1);
    } else {
        // B starts first despite A having been received first.
        new.add_permits(1);
        assert_eq!(new_settled_rx.take().unwrap().await.unwrap(), None);
    }
    let reply: serde_json::Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], 7);
    assert_eq!(
        reply["error"]["message"],
        if cancel_old { "note" } else { "show" }
    );
    if cancel_old {
        new.add_permits(1);
        assert_eq!(new_settled_rx.take().unwrap().await.unwrap(), None);
    } else {
        old.add_permits(1);
        assert_eq!(
            old_settled_rx.take().unwrap().await.unwrap(),
            (cancel_old, None)
        );
        old_return.add_permits(1);
    }
    writer.shutdown().await.unwrap();
    serving.await.unwrap();
    observer.finished();
    drain(&sink);
    let rows = records(home.path());
    let old_fault = rows
        .iter()
        .find(|row| row["event"]["code"] == "tool_error" && row["event"]["operation"] == "note")
        .unwrap();
    assert!(old_fault["event"]["request_seq"].is_null());
    let new_fault = rows
        .iter()
        .find(|row| row["event"]["code"] == "tool_error" && row["event"]["operation"] == "show")
        .unwrap();
    assert!(new_fault["event"]["request_seq"].is_null());
    for row in rows.iter().filter(|row| {
        row["event"]["code"] != "loss_summary" && row["event"]["code"] != "cancel_requested"
    }) {
        assert!(row["event"]["request_seq"].is_null());
        assert_eq!(row["event"]["uncorrelated_reason"], "ambiguous_id");
    }
}

use super::*;
use crate::mcp::parameters::Parameters;
use crate::storage::search_budget::TestPause;
use crate::{ProjectId, SessionId};
use rmcp::ServiceExt as _;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

fn fixture() -> (crate::test_support::TempHome, McpServer, String) {
    let home = crate::test_support::temp_home().unwrap();
    let server = McpServer::new_with_actor_context(
        home.path().join("search.sqlite3"),
        ProjectId("search-worker".into()),
        "search-actor".into(),
        SessionId("search-session".into()),
        None,
        None,
    );
    let added = server.add(Parameters(
        serde_json::from_value(json!({"title":"Search Straße"})).unwrap(),
    ));
    assert_ne!(added.is_error, Some(true), "{added:?}");
    let work = added.structured_content.unwrap()["work"]["short_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let note = server.note(Parameters(
        serde_json::from_value(json!({"work_ref":work,"text":"literal [needle] Straße"})).unwrap(),
    ));
    assert_ne!(note.is_error, Some(true), "{note:?}");
    (home, server, work)
}

/// Release the worker during unwinding if a protocol assertion fails.
struct ReleaseOnDrop(Arc<TestPause>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

type Reader = tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;
type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;
async fn send(writer: &mut Writer, value: Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}
async fn reply(reader: &mut Reader, id: u64) -> Value {
    let value: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(value["id"], id, "{value}");
    value
}
async fn call(writer: &mut Writer, id: u64, name: &str, arguments: Value) {
    send(writer, json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})).await;
}
async fn connect(server: McpServer) -> (Reader, Writer, tokio::task::JoinHandle<()>) {
    let (reader, writer, serving, _eof) = connect_observing_eof(server).await;
    (reader, writer, serving)
}

struct EofObservingTransport<T> {
    inner: T,
    eof: Option<tokio::sync::oneshot::Sender<()>>,
}

impl<T> rmcp::transport::Transport<rmcp::RoleServer> for EofObservingTransport<T>
where
    T: rmcp::transport::Transport<rmcp::RoleServer> + Send,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<rmcp::RoleServer>> {
        let message = self.inner.receive().await;
        if message.is_none()
            && let Some(eof) = self.eof.take()
        {
            let _ = eof.send(());
        }
        message
    }

    fn close(&mut self) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

async fn connect_observing_eof(
    server: McpServer,
) -> (
    Reader,
    Writer,
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (client, io) = tokio::io::duplex(1 << 16);
    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    let transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(tokio::io::split(io));
    let transport = EofObservingTransport {
        inner: server.close_on_eof(transport),
        eof: Some(eof_tx),
    };
    let serving = tokio::spawn(async move {
        let shutdown = server.clone();
        let running = server.serve(transport).await.unwrap();
        running.waiting().await.unwrap();
        shutdown.shutdown_workers().await;
    });
    let (reader, mut writer) = tokio::io::split(client);
    let mut reader = tokio::io::BufReader::new(reader).lines();
    send(&mut writer, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"search-test","version":"0"}}})).await;
    reply(&mut reader, 1).await;
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    (reader, writer, serving, eof_rx)
}

#[tokio::test(flavor = "current_thread")]
async fn search_does_not_block_other_verbs_on_the_same_mcp_connection() {
    let (_home, server, work) = fixture();
    let (pause, entered) = TestPause::new();
    let _release = ReleaseOnDrop(Arc::clone(&pause));
    *server.searches.pause.lock().unwrap() = Some(Arc::clone(&pause));
    let (mut reader, mut writer, serving) = connect(server).await;
    call(&mut writer, 2, "search", json!({"query":"[needle]"})).await;
    tokio::select! {
        result = entered => result.unwrap(),
        line = reader.next_line() => panic!("search returned before reaching pause hook: {line:?}"),
    }
    // The pause rejects a scan on this executor before blocking. A transport
    // that serializes dispatch behind the paused worker can still deadlock
    // without any further protocol event; that requires run cancellation.
    for (id, name, args) in [
        (3, "show", json!({"work_ref":work})),
        (4, "ls", json!({})),
        (5, "next", json!({"peek":true})),
        (
            6,
            "note",
            json!({"work_ref":work,"text":"write while search is paused"}),
        ),
    ] {
        call(&mut writer, id, name, args).await;
        let result = reply(&mut reader, id).await;
        assert!(result.get("error").is_none(), "{result}");
        assert_ne!(result["result"]["isError"], true, "{result}");
    }
    call(&mut writer, 7, "ls", json!({"search":"needle"})).await;
    let busy = reply(&mut reader, 7).await;
    assert_eq!(
        busy["result"]["structuredContent"]["error"]["code"],
        "search_busy"
    );

    pause.release.notify_one();
    let found = reply(&mut reader, 2).await;
    assert_ne!(found["result"]["isError"], true, "{found}");
    assert!(found.to_string().contains(&work));
    writer.shutdown().await.unwrap();
    serving.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_search_cancellation_and_eof_join_the_worker() {
    for cancel in [true, false] {
        let (_home, server, _) = fixture();
        let (pause, entered) = TestPause::new();
        let _release = ReleaseOnDrop(Arc::clone(&pause));
        *server.searches.pause.lock().unwrap() = Some(pause);
        let owner = server.clone();
        let (mut reader, mut writer, serving) = connect(server).await;
        call(&mut writer, 2, "search", json!({"query":"needle"})).await;
        tokio::select! {
            result = entered => result.unwrap(),
            line = reader.next_line() => panic!("search returned before reaching pause hook: {line:?}"),
        }
        if cancel {
            send(&mut writer, json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}})).await;
            call(&mut writer, 3, "show", json!({"work_ref":"w-000000000000"})).await;
            reply(&mut reader, 3).await;
            // Acquiring the slot waits for the original handler's join.
            assert!(owner.searches.job.lock().await.is_none());
        }
        writer.shutdown().await.unwrap();
        serving.await.unwrap();
        assert!(owner.searches.job.lock().await.is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_search_request_keeps_its_handle_for_shutdown() {
    let (_home, server, _) = fixture();
    let (pause, entered) = TestPause::new();
    let _release = ReleaseOnDrop(Arc::clone(&pause));
    *server.searches.pause.lock().unwrap() = Some(pause);
    let caller = server.clone();
    let mut task = tokio::spawn(async move {
        caller
            .blocking_search(CancellationToken::new(), |verbs| {
                verbs.prepare_search("needle", None, chrono::Utc::now())
            })
            .await
    });
    tokio::select! {
        result = entered => result.unwrap(),
        completed = &mut task => panic!("blocking_search returned before reaching pause hook: {completed:?}"),
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(server.searches.job.lock().await.is_some());
    server.shutdown_workers().await;
    assert!(server.searches.job.lock().await.is_none());
}

#[tokio::test]
async fn panicked_search_is_joined_and_does_not_poison_admission() {
    let (_home, server, _) = fixture();
    let failure = server
        .blocking_search(CancellationToken::new(), |_| {
            panic!("injected worker failure")
        })
        .await;
    assert_eq!(
        failure.structured_content.unwrap()["error"]["code"],
        "search_worker_failed"
    );
    let next = server
        .blocking_search(CancellationToken::new(), |verbs| {
            verbs.prepare_search("STRASSE", None, chrono::Utc::now())
        })
        .await;
    assert_ne!(next.is_error, Some(true), "{next:?}");
    server.shutdown_workers().await;
}

#[test]
fn cancellation_after_worker_success_leaves_the_lapse_for_the_next_read() {
    let (_home, server, work) = fixture();
    let verbs = server.verbs();
    let start = chrono::Utc::now();
    verbs
        .claim(
            crate::ClaimInput {
                work_ref: work.clone(),
                ttl_seconds: Some(60),
                recover: None,
            },
            start,
        )
        .unwrap();
    verbs
        .add(
            crate::AddInput {
                title: "Current focus".into(),
                ..crate::AddInput::default()
            },
            start + chrono::Duration::seconds(1),
        )
        .unwrap();
    let now = start + chrono::Duration::seconds(61);
    let cancel = CancellationToken::new();
    // Populate the shared slot before expiry. Even a successful worker
    // must leave it empty until the caller accepts the result.
    verbs
        .ls(
            &crate::LsInput::default(),
            start + chrono::Duration::seconds(2),
        )
        .unwrap();
    assert!(server.work_service.has_idle_read_store());
    let pending = PendingReadStore::default();
    let prepared = server
        .work_service
        .pending_search_result(&pending, || {
            Request::new(cancel.clone()).run(|| verbs.prepare_search("needle", None, now))
        })
        .unwrap();
    assert!(!server.work_service.has_idle_read_store());
    cancel.cancel();
    let refused = server.finish_search(Ok(prepared), &cancel, &pending);
    drop(pending);
    assert!(!server.work_service.has_idle_read_store());
    assert_eq!(
        refused.structured_content.unwrap()["error"]["code"],
        "search_cancelled"
    );
    let next = verbs.ls(&crate::LsInput::default(), now).unwrap();
    assert!(
        next.reminders
            .contains(&crate::work_service::own_claim_lapse_reminder(&work))
    );
}

#[tokio::test]
async fn search_worker_phases_are_merged_into_the_awaiting_call() {
    let (_home, server, _) = fixture();
    let (result, phases) =
        crate::phase_trace::scoped(server.blocking_search(CancellationToken::new(), |verbs| {
            verbs.prepare_search("STRASSE", None, chrono::Utc::now())
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert!(server.work_service.has_idle_read_store());
    assert!(phases.read_snapshot.count > 0, "{phases:?}");
    assert!(phases.sqlite_statement.count > 0, "{phases:?}");
    assert!(phases.receipt_serialize.count > 0, "{phases:?}");
    assert!(!crate::phase_trace::active());
    server.shutdown_workers().await;
}

/// Release a parked synchronous handler on unwind so a failed assertion never
/// hangs runtime teardown.
struct ReleaseAdvisoryOnDrop(crate::work_service::AdvisoryReadPause);

impl Drop for ReleaseAdvisoryOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_worker_runtime_serves_other_calls_while_sync_handler_blocks() {
    let (_home, server, work) = fixture();
    let (peek_pause, mut peek_entered) = crate::work_service::AdvisoryReadPause::new();
    let _release_peek = ReleaseAdvisoryOnDrop(peek_pause.clone());
    let server = server.with_advisory_read_pause(peek_pause.clone());
    let (mut reader, mut writer, serving) = connect(server).await;

    call(&mut writer, 2, "next", json!({"peek": true})).await;
    tokio::select! {
        result = peek_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("next(peek=true) returned before reaching advisory pause: {line:?}"),
    }

    for (id, name, args) in [
        (3, "show", json!({"work_ref": work})),
        (4, "ls", json!({})),
        (5, "ls", json!({"search": null})),
        (6, "task_sync_settings", json!({"action": "status"})),
        (
            7,
            "note",
            json!({"work_ref": work, "text": "write while sync peek blocks one slot"}),
        ),
        (8, "search", json!({"query": "[needle]"})),
    ] {
        call(&mut writer, id, name, args).await;
        let result = reply(&mut reader, id).await;
        assert!(result.get("error").is_none(), "{result}");
        assert_ne!(result["result"]["isError"], true, "{result}");
        if name == "search" {
            assert!(result.to_string().contains(&work), "{result}");
        }
    }

    peek_pause.release();
    let peek = reply(&mut reader, 2).await;
    assert!(peek.get("error").is_none(), "{peek}");
    assert_ne!(peek["result"]["isError"], true, "{peek}");

    writer.shutdown().await.unwrap();
    serving.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_worker_runtime_bounds_two_sync_calls_cancels_queued_write_and_observes_eof() {
    let (_home, server, work) = fixture();
    let (peek_pause, mut peek_entered) = crate::work_service::AdvisoryReadPause::new();
    let _release_peek = ReleaseAdvisoryOnDrop(peek_pause.clone());
    let server = server.with_advisory_read_pause(peek_pause.clone());
    let (pause, search_entered) = TestPause::new();
    let _release_search = ReleaseOnDrop(Arc::clone(&pause));
    *server.searches.pause.lock().unwrap() = Some(pause);
    let (wait_tx, mut wait_entered) = tokio::sync::mpsc::unbounded_channel();
    *server.sync_calls.wait_entered.lock().unwrap() = Some(wait_tx);
    let owner = server.clone();
    let (mut reader, mut writer, serving, eof_seen) = connect_observing_eof(server).await;

    call(&mut writer, 2, "search", json!({"query": "[needle]"})).await;
    tokio::select! {
        result = search_entered => result.unwrap(),
        line = reader.next_line() => panic!("search returned before reaching pause hook: {line:?}"),
    }

    // Occupy both concurrent synchronous slots with two distinct `next(peek=true)` calls.
    call(&mut writer, 3, "next", json!({"peek": true})).await;
    call(&mut writer, 4, "next", json!({"peek": true})).await;
    for _ in 0..2 {
        tokio::select! {
            result = peek_entered.recv() => assert!(result.is_some()),
            line = reader.next_line() => panic!("next(peek=true) returned before reaching advisory pause: {line:?}"),
        }
    }

    // Enqueue a third (N+1) write call and confirm it parked asynchronously on
    // the admission gate before cancelling it so it never starts writing.
    let cancelled_text = "cancelled queued write must not execute";
    call(
        &mut writer,
        5,
        "note",
        json!({"work_ref": work, "text": cancelled_text}),
    )
    .await;
    tokio::select! {
        result = wait_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("queued third sync call replied before waiting: {line:?}"),
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}),
    )
    .await;

    // While both sync slots remain blocked and a search is paused, the 2-worker
    // runtime must still serve ping, search_busy refusal, search cancellation,
    // a follow-up search, and transport EOF recognition.
    send(&mut writer, json!({"jsonrpc":"2.0","id":6,"method":"ping"})).await;
    let pong = reply(&mut reader, 6).await;
    assert!(pong.get("error").is_none(), "{pong}");

    call(&mut writer, 7, "ls", json!({"search": "needle"})).await;
    let busy = reply(&mut reader, 7).await;
    assert_eq!(
        busy["result"]["structuredContent"]["error"]["code"],
        "search_busy"
    );

    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
    )
    .await;
    // Wait until the cancelled search worker joins and clears its slot.
    assert!(owner.searches.job.lock().await.is_none());

    *owner.searches.pause.lock().unwrap() = None;
    call(&mut writer, 8, "search", json!({"query": "[needle]"})).await;
    let found = reply(&mut reader, 8).await;
    assert!(found.get("error").is_none(), "{found}");
    assert_ne!(found["result"]["isError"], true, "{found}");
    assert!(found.to_string().contains(&work), "{found}");

    // Enqueue another write with no explicit cancellation before EOF (proves
    // transport EOF closes admission immediately so it cannot start during
    // rmcp's EOF response drain), plus a write cancelled immediately before
    // EOF (proves a cancelled queued mutation can never be drained as success).
    let eof_text = "queued write without cancel must not execute on eof";
    call(
        &mut writer,
        9,
        "note",
        json!({"work_ref": work, "text": eof_text}),
    )
    .await;
    tokio::select! {
        result = wait_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("queued write #9 replied before waiting: {line:?}"),
    }

    let cancel_before_eof_text = "cancelled queued write racing eof must never succeed";
    call(
        &mut writer,
        10,
        "note",
        json!({"work_ref": work, "text": cancel_before_eof_text}),
    )
    .await;
    tokio::select! {
        result = wait_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("queued write #10 replied before waiting: {line:?}"),
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":10}}),
    )
    .await;

    // Close stdin and confirm transport EOF is observed (and closes admission)
    // while both sync handlers are still paused.
    writer.shutdown().await.unwrap();
    eof_seen.await.unwrap();

    peek_pause.release();

    // Drain every wire message emitted during rmcp's EOF drain before joining.
    let mut drained = std::collections::HashMap::<u64, Value>::new();
    while let Some(line) = reader.next_line().await.unwrap() {
        let value: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            assert!(
                drained.insert(id, value).is_none(),
                "duplicate reply for request {id}"
            );
        }
    }
    serving.await.unwrap();
    assert!(owner.searches.job.lock().await.is_none());

    // Validate every reply drained before rmcp's real-time EOF drain closes.
    // On a multi-thread runtime rmcp's 5s EOF drain timer uses wall-clock time,
    // so required wire delivery is verified separately under a paused clock;
    // here we assert that any drained reply has the expected status and that
    // none of the refused writes ever executed.
    for id in [3_u64, 4] {
        if let Some(peek) = drained.get(&id) {
            assert!(peek.get("error").is_none(), "{peek}");
            assert_ne!(peek["result"]["isError"], true, "{peek}");
        }
    }
    if let Some(eof_refusal) = drained.get(&9) {
        assert_eq!(eof_refusal["result"]["isError"], true, "{eof_refusal}");
        assert_eq!(
            eof_refusal["result"]["structuredContent"]["error"]["code"], "server_shutting_down",
            "{eof_refusal}"
        );
    }
    for id in [5_u64, 10] {
        if let Some(reply) = drained.get(&id) {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let code = reply["result"]["structuredContent"]["error"]["code"].as_str();
            assert!(
                matches!(code, Some("call_cancelled" | "server_shutting_down")),
                "unexpected drained refusal code for cancelled call {id}: {reply}"
            );
        }
    }

    let notes = owner.show(Parameters(
        serde_json::from_value(json!({"work_ref": work, "notes": true})).unwrap(),
    ));
    assert_ne!(notes.is_error, Some(true), "{notes:?}");
    let serialized = serde_json::to_string(&notes.structured_content).unwrap();
    for forbidden in [cancelled_text, eof_text, cancel_before_eof_text] {
        assert!(
            !serialized.contains(forbidden),
            "refused queued write must never have executed ({forbidden}): {notes:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eof_drain_refuses_queued_and_cancelled_writes_as_tool_errors_under_paused_clock() {
    let (_home, server, work) = fixture();
    let (wait_tx, mut wait_entered) = tokio::sync::mpsc::unbounded_channel();
    *server.sync_calls.wait_entered.lock().unwrap() = Some(wait_tx);
    let owner = server.clone();

    // Occupy both synchronous admission permits asynchronously so rmcp's EOF
    // drain runs under Tokio's paused clock without wall-clock deadline risk.
    let permit_one = owner
        .sync_calls
        .admit(&CancellationToken::new())
        .await
        .unwrap();
    let permit_two = owner
        .sync_calls
        .admit(&CancellationToken::new())
        .await
        .unwrap();

    let (mut reader, mut writer, serving, eof_seen) = connect_observing_eof(server).await;

    let eof_text = "queued write without cancel must be refused on eof under paused clock";
    call(
        &mut writer,
        2,
        "note",
        json!({"work_ref": work, "text": eof_text}),
    )
    .await;
    tokio::select! {
        result = wait_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("queued write #2 replied before waiting: {line:?}"),
    }

    let cancel_text = "cancelled write racing eof must never succeed under paused clock";
    call(
        &mut writer,
        3,
        "note",
        json!({"work_ref": work, "text": cancel_text}),
    )
    .await;
    tokio::select! {
        result = wait_entered.recv() => assert!(result.is_some()),
        line = reader.next_line() => panic!("queued write #3 replied before waiting: {line:?}"),
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
    )
    .await;

    writer.shutdown().await.unwrap();
    eof_seen.await.unwrap();

    // Release both permits after EOF closed admission so shutdown_workers()
    // completes cleanly while proving neither queued write can start.
    drop(permit_one);
    drop(permit_two);

    let mut drained = std::collections::HashMap::<u64, Value>::new();
    while let Some(line) = reader.next_line().await.unwrap() {
        let value: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            assert!(
                drained.insert(id, value).is_none(),
                "duplicate reply for request {id}"
            );
        }
    }
    serving.await.unwrap();

    // Under a paused clock rmcp's EOF drain cannot expire prematurely, so the
    // un-cancelled queued write deterministically delivers server_shutting_down.
    let eof_refusal = drained
        .get(&2)
        .unwrap_or_else(|| panic!("missing EOF-drained refusal for queued write #2: {drained:?}"));
    assert_eq!(eof_refusal["result"]["isError"], true, "{eof_refusal}");
    assert_eq!(
        eof_refusal["result"]["structuredContent"]["error"]["code"], "server_shutting_down",
        "{eof_refusal}"
    );

    if let Some(cancel_reply) = drained.get(&3) {
        assert_eq!(cancel_reply["result"]["isError"], true, "{cancel_reply}");
        let code = cancel_reply["result"]["structuredContent"]["error"]["code"].as_str();
        assert!(
            matches!(code, Some("call_cancelled" | "server_shutting_down")),
            "unexpected drained refusal code for cancelled call #3: {cancel_reply}"
        );
    }

    let notes = owner.show(Parameters(
        serde_json::from_value(json!({"work_ref": work, "notes": true})).unwrap(),
    ));
    assert_ne!(notes.is_error, Some(true), "{notes:?}");
    let serialized = serde_json::to_string(&notes.structured_content).unwrap();
    for forbidden in [eof_text, cancel_text] {
        assert!(
            !serialized.contains(forbidden),
            "refused queued write must never have executed ({forbidden}): {notes:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn sync_call_gate_cancels_while_saturated_and_shutdown_waits_for_active_guards() {
    use crate::mcp::sync_calls::{AdmissionRefusal, SyncCalls};
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    let gate = SyncCalls::default();
    let first = gate.admit(&CancellationToken::new()).await.unwrap();
    let second = gate.admit(&CancellationToken::new()).await.unwrap();

    // A third caller parks asynchronously and resolves with Cancelled as soon
    // as its token cancels, while both permits remain held.
    let cancel = CancellationToken::new();
    let mut queued = std::pin::pin!(gate.admit(&cancel));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        matches!(queued.as_mut().poll(&mut cx), Poll::Pending),
        "third sync caller must wait while both permits are held"
    );
    cancel.cancel();
    let cancelled = queued.await.unwrap_err();
    assert_eq!(cancelled, AdmissionRefusal::Cancelled);
    let cancelled_wire = cancelled.into_tool_result();
    assert_eq!(cancelled_wire.is_error, Some(true), "{cancelled_wire:?}");
    assert_eq!(
        cancelled_wire.structured_content.as_ref().unwrap()["error"]["code"],
        "call_cancelled"
    );

    let mut shutting_down = std::pin::pin!(gate.shutdown());
    assert!(
        matches!(shutting_down.as_mut().poll(&mut cx), Poll::Pending),
        "shutdown barrier must remain pending while active sync guards are held"
    );

    let refused = gate.admit(&CancellationToken::new()).await.unwrap_err();
    assert_eq!(refused, AdmissionRefusal::ShuttingDown);
    let refused_wire = refused.into_tool_result();
    assert_eq!(refused_wire.is_error, Some(true), "{refused_wire:?}");
    assert_eq!(
        refused_wire.structured_content.as_ref().unwrap()["error"]["code"],
        "server_shutting_down"
    );

    drop(first);
    assert!(
        matches!(shutting_down.as_mut().poll(&mut cx), Poll::Pending),
        "shutdown barrier must wait for every active sync guard"
    );
    drop(second);
    shutting_down.await;

    assert_eq!(
        gate.admit(&CancellationToken::new()).await.unwrap_err(),
        AdmissionRefusal::ShuttingDown
    );
}

#[tokio::test(flavor = "current_thread")]
async fn shared_admission_close_blocks_search_and_sync_calls_before_token_cancel() {
    use crate::mcp::sync_calls::AdmissionRefusal;
    use std::sync::atomic::Ordering;

    let (_home, server, _) = fixture();
    // Publishing only the shared atomic flag (before any CancellationToken
    // wakeups run) must immediately close both synchronous-call and search
    // admission without spawning a search worker or touching SQLite.
    server.admission_closed.store(true, Ordering::Release);

    assert_eq!(
        server
            .sync_calls
            .admit(&CancellationToken::new())
            .await
            .unwrap_err(),
        AdmissionRefusal::ShuttingDown
    );

    let search_refusal = server
        .blocking_search(CancellationToken::new(), |_| {
            panic!("search closure must not run after shared admission close")
        })
        .await;
    assert_eq!(search_refusal.is_error, Some(true), "{search_refusal:?}");
    assert_eq!(
        search_refusal.structured_content.as_ref().unwrap()["error"]["code"],
        "search_cancelled"
    );
}

#[test]
fn blocking_search_classifier_matches_ls_input_routing() {
    use crate::LsInput;
    use crate::mcp::arguments::LsArgs;
    use rmcp::model::CallToolRequestParams;

    for (raw_args, expected_blocking) in [
        (json!({}), false),
        (json!({"search": null}), false),
        (json!({"search": ""}), true),
        (json!({"search": "needle"}), true),
    ] {
        let ls_args: LsArgs = serde_json::from_value(raw_args.clone()).unwrap();
        let ls_input = LsInput::from(ls_args);
        let mut params = CallToolRequestParams::new("ls");
        params.arguments = raw_args.as_object().cloned();
        assert_eq!(
            crate::mcp::is_blocking_search_call(&params),
            ls_input.search.is_some(),
            "classifier disagreed with LsInput routing for {raw_args}"
        );
        assert_eq!(
            crate::mcp::is_blocking_search_call(&params),
            expected_blocking,
            "unexpected classification for {raw_args}"
        );
    }

    let mut non_string_ls = CallToolRequestParams::new("ls");
    non_string_ls.arguments = json!({"search": 123}).as_object().cloned();
    assert!(!crate::mcp::is_blocking_search_call(&non_string_ls));

    assert!(crate::mcp::is_blocking_search_call(
        &CallToolRequestParams::new("search")
    ));
    for sync_tool in ["next", "show", "note", "add", "task_sync_settings"] {
        assert!(
            !crate::mcp::is_blocking_search_call(&CallToolRequestParams::new(sync_tool)),
            "{sync_tool} must take the gated synchronous path"
        );
    }
}

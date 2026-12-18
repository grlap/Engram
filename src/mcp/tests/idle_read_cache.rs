use super::*;
use crate::{ProjectId, SessionId};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn init_mcp_fixture() -> (crate::test_support::TempHome, PathBuf, McpServer, String) {
    let home = crate::test_support::temp_home().expect("temp home");
    let database = home.path().join("idle-read-cache.sqlite3");
    let server = McpServer::new_with_actor_context(
        database.clone(),
        ProjectId("idle-read-cache".into()),
        "mcp-actor".into(),
        SessionId("mcp-session".into()),
        None,
        None,
    );
    let added = server.add(Parameters(
        serde_json::from_value(json!({
            "title": "Idle read cache target",
            "notes": ["initial idle read cache search needle"]
        }))
        .unwrap(),
    ));
    assert_ne!(added.is_error, Some(true), "{added:?}");
    let work_ref = added.structured_content.unwrap()["work"]["short_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    (home, database, server, work_ref)
}

#[tokio::test]
async fn idle_read_cache_reuses_connection_bounds_cache_and_reports_honest_opens() {
    let (_home, database, server, work_ref) = init_mcp_fixture();
    assert!(!server.work_service.has_idle_read_store());

    // First read performs 1 physical open (0 reuse validations) and parks
    // the bounded 4 MiB read-only connection.
    let (first, first_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_ne!(first.is_error, Some(true), "{first:?}");
    assert_eq!(first_phases.store_open.count, 1, "{first_phases:?}");
    assert_eq!(
        first_phases.read_reuse_validate.count, 0,
        "{first_phases:?}"
    );
    assert!(first_phases.sqlite_statement.count > 0, "{first_phases:?}");
    assert!(server.work_service.has_idle_read_store());
    assert_eq!(server.work_service.idle_read_cache_size(), Some(-4_096));

    // Repeated reads reuse the single idle slot with 0 physical opens,
    // 1 reuse validation, and honest SQL profiling.
    let (second, second_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_eq!(second.structured_content, first.structured_content);
    assert_eq!(second_phases.store_open.count, 0, "{second_phases:?}");
    assert_eq!(
        second_phases.read_reuse_validate.count, 1,
        "{second_phases:?}"
    );
    assert!(
        second_phases.sqlite_statement.count > 0,
        "{second_phases:?}"
    );
    assert!(server.work_service.has_idle_read_store());

    // Untraced read followed by traced reads keeps SQL profiling synced.
    let untraced = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_eq!(untraced.structured_content, first.structured_content);
    assert!(server.work_service.has_idle_read_store());

    let (peek, peek_phases) = crate::phase_trace::scoped(async {
        server.next(Parameters(
            serde_json::from_value(json!({"peek": true})).unwrap(),
        ))
    })
    .await;
    assert_ne!(peek.is_error, Some(true), "{peek:?}");
    assert_eq!(peek_phases.store_open.count, 0, "{peek_phases:?}");
    assert_eq!(peek_phases.read_reuse_validate.count, 1, "{peek_phases:?}");
    assert!(peek_phases.sqlite_statement.count > 0, "{peek_phases:?}");
    assert!(server.work_service.has_idle_read_store());

    let (listed, ls_phases) = crate::phase_trace::scoped(async {
        server
            .verbs()
            .ls(&crate::LsInput::default(), chrono::Utc::now())
    })
    .await;
    assert!(listed.is_ok(), "{listed:?}");
    assert_eq!(ls_phases.store_open.count, 0, "{ls_phases:?}");
    assert_eq!(ls_phases.read_reuse_validate.count, 1, "{ls_phases:?}");
    assert!(ls_phases.sqlite_statement.count > 0, "{ls_phases:?}");

    let (mems, mem_phases) = crate::phase_trace::scoped(async {
        server.memories(Parameters(serde_json::from_value(json!({})).unwrap()))
    })
    .await;
    assert_ne!(mems.is_error, Some(true), "{mems:?}");
    assert_eq!(mem_phases.store_open.count, 0, "{mem_phases:?}");
    assert_eq!(mem_phases.read_reuse_validate.count, 1, "{mem_phases:?}");
    assert!(mem_phases.sqlite_statement.count > 0, "{mem_phases:?}");

    // Read-only MCP server also gets the single bounded idle read-only slot.
    let ro_server = McpServer::new_read_only_with_actor_context(
        database,
        ProjectId("idle-read-cache".into()),
        "ro-actor".into(),
        SessionId("ro-session".into()),
        None,
        None,
    );
    let (ro1, ro1_phases) = crate::phase_trace::scoped(async {
        ro_server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_ne!(ro1.is_error, Some(true), "{ro1:?}");
    assert_eq!(ro1_phases.store_open.count, 1);
    assert_eq!(ro_server.work_service.idle_read_cache_size(), Some(-4_096));

    let (ro2, ro2_phases) = crate::phase_trace::scoped(async {
        ro_server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_eq!(ro2.structured_content, ro1.structured_content);
    assert_eq!(ro2_phases.store_open.count, 0);
    assert_eq!(ro2_phases.read_reuse_validate.count, 1);

    // A non-reuse `one_read_connection` read (`task_sync_basis`) on an
    // MCP-enabled service stays on the fresh read-only snapshot path without
    // consuming or evicting the warm parked MCP idle handle.
    let (basis, basis_phases) = crate::phase_trace::scoped(async {
        ro_server.work_service.task_sync_basis(chrono::Utc::now())
    })
    .await;
    assert!(basis.is_ok(), "task_sync_basis must succeed: {basis:?}");
    assert_eq!(
        basis_phases.store_open.count, 1,
        "Basis must open one fresh read-only connection: {basis_phases:?}"
    );
    assert_eq!(
        basis_phases.read_reuse_validate.count, 0,
        "Basis must not check out the MCP idle slot: {basis_phases:?}"
    );
    assert_eq!(
        ro_server.work_service.try_has_idle_read_store(),
        Ok(true),
        "Basis must leave the warm parked MCP idle slot occupied"
    );
    let (ro3, ro3_phases) = crate::phase_trace::scoped(async {
        ro_server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_eq!(ro3.structured_content, ro1.structured_content);
    assert_eq!(
        ro3_phases.store_open.count, 0,
        "MCP read after Basis must still hit the warm slot: {ro3_phases:?}"
    );
    assert_eq!(ro3_phases.read_reuse_validate.count, 1);
}

#[tokio::test]
async fn idle_read_cache_sees_external_commits_and_never_pins_wal_checkpoint() {
    let (_home, database, server, work_ref) = init_mcp_fixture();
    let initial = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref, "notes": true})).unwrap(),
    ));
    assert_ne!(initial.is_error, Some(true), "{initial:?}");
    assert!(server.work_service.has_idle_read_store());

    // External writer commits a note on an independent connection.
    let external = crate::LocalWorkService::new(
        database.clone(),
        ProjectId("idle-read-cache".into()),
        "external-actor".into(),
        SessionId("external-session".into()),
        None,
    );
    let external_verbs = crate::AgentVerbs::with_shared_service(
        Arc::new(external),
        "external-actor".into(),
        SessionId("external-session".into()),
    );
    let marker = "cross-connection-freshness-marker";
    external_verbs
        .note(
            &crate::NoteInput {
                work_ref: Some(work_ref.clone()),
                text: marker.into(),
                refs: Vec::new(),
                status: false,
                decision: false,
            },
            chrono::Utc::now(),
        )
        .expect("external note");

    // Reused read-only connection immediately sees the external commit.
    let (refreshed, refreshed_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref, "notes": true})).unwrap(),
        ))
    })
    .await;
    assert_ne!(refreshed.is_error, Some(true), "{refreshed:?}");
    assert_eq!(refreshed_phases.store_open.count, 0, "{refreshed_phases:?}");
    assert_eq!(
        refreshed_phases.read_reuse_validate.count, 1,
        "{refreshed_phases:?}"
    );
    let body = serde_json::to_string(&refreshed.structured_content).unwrap();
    assert!(body.contains(marker), "{body}");
    assert!(server.work_service.has_idle_read_store());

    // While the MCP server sits idle holding its single read-only connection,
    // an external WAL TRUNCATE checkpoint must complete unblocked (busy == 0).
    let checkpointer = rusqlite::Connection::open(&database).expect("open checkpointer");
    let (busy, _log, _checkpointed): (i64, i64, i64) = checkpointer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .expect("wal_checkpoint(TRUNCATE)");
    assert_eq!(
        busy, 0,
        "idle read-only handle must never pin WAL checkpoint"
    );
    drop(checkpointer);

    // Subsequent reused read still succeeds after full WAL truncation.
    let (after_ckpt, ckpt_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref, "notes": true})).unwrap(),
        ))
    })
    .await;
    assert_ne!(after_ckpt.is_error, Some(true), "{after_ckpt:?}");
    assert_eq!(ckpt_phases.store_open.count, 0, "{ckpt_phases:?}");
    let after_body = serde_json::to_string(&after_ckpt.structured_content).unwrap();
    assert!(after_body.contains(marker), "{after_body}");
}

struct ReleaseOnDrop(Arc<crate::storage::search_budget::TestPause>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

struct ReleaseAdvisoryPauseOnDrop(crate::work_service::AdvisoryReadPause);

impl Drop for ReleaseAdvisoryPauseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

async fn send_duplex_json(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: Value) {
    use tokio::io::AsyncWriteExt as _;
    writer
        .write_all(format!("{msg}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn idle_read_cache_discards_on_refusal_cancellation_and_unwind() {
    let (_home, _database, server, work_ref) = init_mcp_fixture();

    // Populate idle slot.
    let ok = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(ok.is_error, Some(true), "{ok:?}");
    assert!(server.work_service.has_idle_read_store());

    // A tool refusal taints and discards the read-only connection.
    let refused = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": "w-000000000000"})).unwrap(),
    ));
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    assert!(
        !server.work_service.has_idle_read_store(),
        "refused read must discard connection rather than park it"
    );

    // Repopulate, then unwind inside a read scope.
    let ok2 = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(ok2.is_error, Some(true), "{ok2:?}");
    assert!(server.work_service.has_idle_read_store());

    let service = Arc::clone(&server.work_service);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = service.one_read_connection_result::<(), StoreError>(|| {
            let _ = service
                .own_claim_lapse_reminder(None, chrono::Utc::now())
                .expect("read inside scope before panic");
            panic!("intentional unwind inside read scope");
        });
    }));
    assert!(unwound.is_err());
    assert!(
        !server.work_service.has_idle_read_store(),
        "panicking read scope must discard its connection"
    );

    // Repopulate, then cancel a blocking search mid-flight after it has
    // checked out the idle read-only connection inside SQLite search.
    // `TestPause` wakes directly from the child cancellation token, so we do
    // not race `release.notify_one()` against cancellation forwarding.
    let ok3 = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(ok3.is_error, Some(true), "{ok3:?}");
    assert!(server.work_service.has_idle_read_store());

    let (pause, entered) = crate::storage::search_budget::TestPause::new();
    let _release_on_drop = ReleaseOnDrop(Arc::clone(&pause));
    *server.searches.pause.lock().unwrap() = Some(Arc::clone(&pause));
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let search_server = server.clone();
    let search_token = cancel_token.clone();
    let mut search_task = tokio::spawn(async move {
        search_server
            .blocking_search(search_token, |verbs| {
                verbs.prepare_search("initial idle read cache", Some(10), chrono::Utc::now())
            })
            .await
    });
    tokio::select! {
        res = entered => res.expect("search entered SQLite pause"),
        done = &mut search_task => panic!("search completed before reaching SQLite pause: {done:?}"),
    }
    assert_eq!(
        server.work_service.try_has_idle_read_store(),
        Ok(false),
        "idle connection must be checked out and uncontended by the running search"
    );
    cancel_token.cancel();
    let cancelled = search_task.await.expect("join cancelled search");
    *server.searches.pause.lock().unwrap() = None;
    assert_eq!(cancelled.is_error, Some(true), "{cancelled:?}");
    assert!(
        !server.work_service.has_idle_read_store(),
        "cancelled search must discard its connection and leave no hooks"
    );

    // Repopulate, then simulate an advisory SQL/decode failure converted to an
    // informational error class inside an Ok-returning read scope: the scope
    // must taint and discard the connection rather than re-park it.
    let ok4 = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(ok4.is_error, Some(true), "{ok4:?}");
    assert!(server.work_service.has_idle_read_store());
    let advisory_ok: Result<&'static str, crate::StoreError> =
        server.work_service.one_read_connection_result(|| {
            let _ = server
                .work_service
                .work_authored_contract(&work_ref, chrono::Utc::now())?;
            assert_eq!(
                server.work_service.try_has_idle_read_store(),
                Ok(false),
                "read inside read scope must check out the parked idle handle without holding the slot mutex"
            );
            Ok(crate::work_service::advisory_error_class(
                &crate::StoreError::InvalidWorkProjection("simulated advisory decode error".into()),
            ))
        });
    assert_eq!(advisory_ok.unwrap(), "work_projection_invalid");
    assert!(
        !server.work_service.has_idle_read_store(),
        "advisory error downgraded inside read scope must discard its connection"
    );
}

#[tokio::test]
async fn idle_read_cache_falls_back_to_fresh_open_while_busy_without_blocking() {
    let (_home, _database, server, work_ref) = init_mcp_fixture();

    // Populate the single idle slot first.
    let warm = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(warm.is_error, Some(true), "{warm:?}");
    assert!(server.work_service.has_idle_read_store());

    let (pause, mut entered) = crate::work_service::AdvisoryReadPause::new();
    let _release_on_drop = ReleaseAdvisoryPauseOnDrop(pause.clone());
    let release = pause.clone();
    let server = server.with_advisory_read_pause(pause);

    // Start a next(peek) on a blocking worker that checks out the single idle
    // slot and pauses inside its read snapshot. Race hook entry against early
    // worker completion so an early error cannot stall on `entered.recv()`.
    let paused_server = server.clone();
    let mut paused_task = tokio::task::spawn_blocking(move || {
        paused_server.next(Parameters(
            serde_json::from_value(json!({"peek": true})).unwrap(),
        ))
    });
    tokio::select! {
        entered = entered.recv() => {
            assert!(entered.is_some(), "paused peek entered");
        }
        early = &mut paused_task => {
            panic!("paused next(peek) exited before reaching advisory hook: {early:?}");
        }
    }
    assert_eq!(
        server.work_service.try_has_idle_read_store(),
        Ok(false),
        "slot must be empty and uncontended while checked out"
    );

    // Concurrent show must not block on the paused reader; it opens an
    // independent fresh read-only connection instead.
    let (concurrent, concurrent_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_ne!(concurrent.is_error, Some(true), "{concurrent:?}");
    assert_eq!(
        concurrent_phases.store_open.count, 1,
        "busy slot must fall back to fresh open: {concurrent_phases:?}"
    );
    assert_eq!(
        concurrent_phases.read_reuse_validate.count, 0,
        "{concurrent_phases:?}"
    );

    release.release();
    let paused_result = paused_task.await.expect("join paused next(peek)");
    assert_ne!(paused_result.is_error, Some(true), "{paused_result:?}");
    // At most one idle connection is parked after both finish.
    assert!(server.work_service.has_idle_read_store());
}

#[test]
fn idle_read_cache_enforces_operation_deadline_and_restores_ordinary_timeout() {
    let (_home, database, seed_server, work_ref) = init_mcp_fixture();
    drop(seed_server);

    // Switch this isolated synthetic DB to rollback-journal mode so an
    // external BEGIN EXCLUSIVE genuinely blocks readers with SQLITE_BUSY.
    let mode_conn = rusqlite::Connection::open(&database).expect("open mode switcher");
    let mode: String = mode_conn
        .query_row("PRAGMA journal_mode = DELETE;", [], |row| row.get(0))
        .expect("switch to DELETE journal mode");
    assert_eq!(mode.to_ascii_lowercase(), "delete");
    drop(mode_conn);

    let server = McpServer::new_read_only_with_actor_context(
        database.clone(),
        ProjectId("idle-read-cache".into()),
        "mcp-actor".into(),
        SessionId("mcp-session".into()),
        None,
        None,
    );

    // Warm the idle read-only slot and capture its ordinary busy_timeout.
    let warm = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(warm.is_error, Some(true), "{warm:?}");
    let ordinary_timeout = server
        .work_service
        .idle_read_busy_timeout_ms()
        .expect("parked idle busy timeout");
    assert!(ordinary_timeout > 0);

    // Hold an exclusive lock on an independent connection: succeeds immediately
    // because the parked idle read-only handle holds no open transaction or lock.
    let locker = rusqlite::Connection::open(&database).expect("open locker");
    locker
        .execute_batch("BEGIN EXCLUSIVE;")
        .expect("acquire exclusive lock while idle read-only handle is parked");

    let (expired_result, expired_phases) =
        crate::storage::operation_deadline::with_test_clock(|_| {
            let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
                Duration::from_millis(50),
            );
            crate::storage::operation_deadline::advance_test_clock(Duration::from_millis(60));
            crate::phase_trace::capture(|| {
                server.next(Parameters(
                    serde_json::from_value(json!({"peek": true})).unwrap(),
                ))
            })
        });
    assert_eq!(
        expired_result.is_error,
        Some(true),
        "expired deadline under exclusive lock must refuse: {expired_result:?}"
    );
    assert_eq!(
        expired_phases.read_reuse_validate.count, 1,
        "expired deadline must run on the checked-out idle handle: {expired_phases:?}"
    );
    assert_eq!(
        expired_phases.store_open.count, 0,
        "expired deadline during reuse must not retry a fresh open: {expired_phases:?}"
    );
    assert!(
        !server.work_service.has_idle_read_store(),
        "failed deadline reuse must discard the connection"
    );

    locker.execute_batch("ROLLBACK;").expect("release lock");

    // Re-warm and verify `show` (through `with_claim_lapse`) also refuses
    // immediately on an expired reuse deadline without falling back to a fresh
    // open in either `own_claim_lapse_reminder` or `show_within`.
    let warm_for_show = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(warm_for_show.is_error, Some(true), "{warm_for_show:?}");
    assert!(server.work_service.has_idle_read_store());

    locker
        .execute_batch("BEGIN EXCLUSIVE;")
        .expect("re-acquire exclusive lock");
    let (expired_show, expired_show_phases) =
        crate::storage::operation_deadline::with_test_clock(|_| {
            let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
                Duration::from_millis(50),
            );
            crate::storage::operation_deadline::advance_test_clock(Duration::from_millis(60));
            crate::phase_trace::capture(|| {
                server.show(Parameters(
                    serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
                ))
            })
        });
    assert_eq!(
        expired_show.is_error,
        Some(true),
        "expired deadline on show must refuse without fresh fallback: {expired_show:?}"
    );
    assert_eq!(
        expired_show_phases.read_reuse_validate.count, 1,
        "{expired_show_phases:?}"
    );
    assert_eq!(
        expired_show_phases.store_open.count, 0,
        "expired deadline in with_claim_lapse must not retry fresh open: {expired_show_phases:?}"
    );
    assert!(!server.work_service.has_idle_read_store());

    locker.execute_batch("ROLLBACK;").expect("release lock");
    drop(locker);

    // Run a healthy read inside an unexpired operation_deadline scope and
    // verify the parked connection restores its exact ordinary busy_timeout.
    let ok = crate::storage::operation_deadline::with_test_clock(|_| {
        let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
            Duration::from_secs(60),
        );
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    });
    assert_ne!(ok.is_error, Some(true), "{ok:?}");
    assert!(server.work_service.has_idle_read_store());
    assert_eq!(
        server.work_service.idle_read_busy_timeout_ms(),
        Some(ordinary_timeout),
        "parked connection must restore ordinary busy_timeout after deadline scope"
    );

    // Also run a reused read inside an unexpired deadline scope and confirm
    // ordinary busy_timeout is still restored afterwards.
    let ok_reused = crate::storage::operation_deadline::with_test_clock(|_| {
        let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
            Duration::from_secs(60),
        );
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    });
    assert_ne!(ok_reused.is_error, Some(true), "{ok_reused:?}");
    assert!(server.work_service.has_idle_read_store());
    assert_eq!(
        server.work_service.idle_read_busy_timeout_ms(),
        Some(ordinary_timeout),
        "reused connection must restore ordinary busy_timeout after deadline scope"
    );
}

#[tokio::test]
async fn idle_read_cache_revalidates_schema_change_and_identity() {
    let (_home, database, server, work_ref) = init_mcp_fixture();
    let warm = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(warm.is_error, Some(true), "{warm:?}");
    assert!(server.work_service.has_idle_read_store());

    // Bump SQLite schema_version via an independent connection (create + drop
    // a scratch table so Engram's schema remains valid while cookie advances).
    let ddl = rusqlite::Connection::open(&database).expect("open ddl conn");
    ddl.execute_batch(
        "CREATE TABLE _engram_schema_cookie_probe (id INTEGER PRIMARY KEY);
         DROP TABLE _engram_schema_cookie_probe;",
    )
    .expect("bump schema cookie");
    drop(ddl);

    let (after_ddl, ddl_phases) = crate::phase_trace::scoped(async {
        server.show(Parameters(
            serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
        ))
    })
    .await;
    assert_ne!(after_ddl.is_error, Some(true), "{after_ddl:?}");
    assert_eq!(
        ddl_phases.read_reuse_validate.count, 1,
        "revalidation must run and detect cookie drift: {ddl_phases:?}"
    );
    assert_eq!(
        ddl_phases.store_open.count, 1,
        "cookie drift must discard stale handle and reopen fresh: {ddl_phases:?}"
    );
    assert!(server.work_service.has_idle_read_store());

    // A schema-cookie mismatch under an already-expired shared deadline must
    // refuse without starting a fresh admission after the deadline.
    let ddl2 = rusqlite::Connection::open(&database).expect("open second ddl conn");
    ddl2.execute_batch(
        "CREATE TABLE _engram_schema_cookie_probe2 (id INTEGER PRIMARY KEY);
         DROP TABLE _engram_schema_cookie_probe2;",
    )
    .expect("bump schema cookie a second time");
    drop(ddl2);

    let (expired_ddl, expired_ddl_phases) =
        crate::storage::operation_deadline::with_test_clock(|_| {
            let _deadline = crate::storage::operation_deadline::OperationDeadlineScope::lasting(
                Duration::from_millis(50),
            );
            crate::storage::operation_deadline::advance_test_clock(Duration::from_millis(60));
            crate::phase_trace::capture(|| {
                server.show(Parameters(
                    serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
                ))
            })
        });
    assert_eq!(
        expired_ddl.is_error,
        Some(true),
        "schema-cookie drift after expired deadline must refuse: {expired_ddl:?}"
    );
    assert_eq!(
        expired_ddl_phases.read_reuse_validate.count, 1,
        "{expired_ddl_phases:?}"
    );
    assert_eq!(
        expired_ddl_phases.store_open.count, 0,
        "schema-cookie drift after expired deadline must not open fresh: {expired_ddl_phases:?}"
    );
    assert!(!server.work_service.has_idle_read_store());

    // Re-warm before file-identity replacement checks.
    let rewarm = server.show(Parameters(
        serde_json::from_value(json!({"work_ref": work_ref})).unwrap(),
    ));
    assert_ne!(rewarm.is_error, Some(true), "{rewarm:?}");
    assert!(server.work_service.has_idle_read_store());

    #[cfg(unix)]
    {
        // Replace the database file atomically with a distinct synthetic store
        // (new inode) while the old descriptor is still parked in the slot.
        let replacement_home = crate::test_support::temp_home().expect("replacement home");
        let replacement_db = replacement_home.path().join("replacement.sqlite3");
        let replacement_server = McpServer::new_with_actor_context(
            replacement_db.clone(),
            ProjectId("idle-read-cache".into()),
            "mcp-actor".into(),
            SessionId("mcp-session".into()),
            None,
            None,
        );
        let added_b = replacement_server.add(Parameters(
            serde_json::from_value(json!({"title": "Replacement DB distinct item"})).unwrap(),
        ));
        assert_ne!(added_b.is_error, Some(true), "{added_b:?}");
        let replacement_ref = added_b.structured_content.unwrap()["work"]["short_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(replacement_server);

        let staged = database.with_extension("sqlite3.replacement");
        std::fs::copy(&replacement_db, &staged).expect("stage replacement db");
        let _ = std::fs::remove_file(format!("{}-wal", database.display()));
        let _ = std::fs::remove_file(format!("{}-shm", database.display()));
        std::fs::rename(&staged, &database).expect("atomic rename replacement db");

        let (replaced, replaced_phases) = crate::phase_trace::scoped(async {
            server.show(Parameters(
                serde_json::from_value(json!({"work_ref": replacement_ref})).unwrap(),
            ))
        })
        .await;
        assert_ne!(replaced.is_error, Some(true), "{replaced:?}");
        assert_eq!(
            replaced_phases.store_open.count, 1,
            "changed inode must discard stale handle and reopen fresh: {replaced_phases:?}"
        );
        assert!(
            serde_json::to_string(&replaced.structured_content)
                .unwrap()
                .contains("Replacement DB distinct item")
        );

        // Removing the database file must discard the parked handle and refuse
        // cleanly with store_not_initialized instead of reading an unlinked FD.
        std::fs::remove_file(&database).expect("remove db");
        let _ = std::fs::remove_file(format!("{}-wal", database.display()));
        let _ = std::fs::remove_file(format!("{}-shm", database.display()));
        let missing = server.show(Parameters(
            serde_json::from_value(json!({"work_ref": replacement_ref})).unwrap(),
        ));
        assert_eq!(missing.is_error, Some(true), "{missing:?}");
        assert!(
            serde_json::to_string(&missing.structured_content)
                .unwrap()
                .contains("store_not_initialized"),
            "{missing:?}"
        );
        assert!(!server.work_service.has_idle_read_store());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_read_cache_live_process_eof_drop_releases_db_and_sidecar_handles() {
    use rmcp::ServiceExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

    let (_home, database, seed_server, work_ref) = init_mcp_fixture();
    drop(seed_server);

    // Run a pure-read MCP server over an in-process duplex transport so the
    // test process remains alive after EOF and drop; any leaked SQLite or
    // identity handle would fail the immediate rename below on Windows.
    let server = McpServer::new_read_only_with_actor_context(
        database.clone(),
        ProjectId("idle-read-cache".into()),
        "ro-actor".into(),
        SessionId("ro-session".into()),
        None,
        None,
    );
    let work_service_weak = Arc::downgrade(&server.work_service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_transport = rmcp::transport::IntoTransport::<
        rmcp::RoleServer,
        std::io::Error,
        rmcp::transport::async_rw::TransportAdapterAsyncRW,
    >::into_transport(tokio::io::split(server_io));
    let transport = server.close_on_eof(server_transport);
    let serving = tokio::spawn(async move {
        let running = server.serve(transport).await.expect("serve duplex mcp");
        let shutdown = running.service().clone();
        let res = running.waiting().await;
        shutdown.shutdown_workers().await;
        res
    });

    let (read_half, mut write_half) = tokio::io::split(client_io);
    let mut lines = tokio::io::BufReader::new(read_half).lines();
    send_duplex_json(
        &mut write_half,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "idle-handle-release", "version": "0" }
            }
        }),
    )
    .await;
    let init_reply: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init_reply["id"], 1);
    send_duplex_json(
        &mut write_half,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    send_duplex_json(
        &mut write_half,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "show", "arguments": { "work_ref": work_ref } }
        }),
    )
    .await;
    let show_reply: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(show_reply["id"], 2);
    assert_ne!(show_reply["result"]["isError"], true, "{show_reply}");
    {
        let active = work_service_weak
            .upgrade()
            .expect("service alive before EOF");
        assert!(
            active.has_idle_read_store(),
            "pure-read MCP call must park the idle read-only handle before EOF"
        );
    }

    // Close client stdin (EOF) and await full server shutdown and drop while
    // this process stays alive.
    write_half.shutdown().await.unwrap();
    drop(write_half);
    drop(lines);
    let quit = serving.await.expect("join duplex server");
    assert!(quit.is_ok(), "{quit:?}");
    assert!(
        work_service_weak.upgrade().is_none(),
        "EOF shutdown must drop the MCP service and its parked idle read-only store"
    );

    // Immediately rename the DB file and remove any WAL/SHM sidecars in-process
    // without exiting: proves zero leaked SQLite or file-identity handles.
    let renamed = database.with_extension("sqlite3.in-process-released");
    std::fs::rename(&database, &renamed)
        .expect("drained in-process MCP server must release engram.db immediately");
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", database.display()));
        if sidecar.exists() {
            std::fs::remove_file(&sidecar).expect("drained MCP server must release sidecars");
        }
    }

    // Install a distinct offline replacement DB at the exact same path and
    // verify a freshly opened MCP server serves the new item cleanly.
    let (_repl_home, repl_db, repl_server, repl_ref) = init_mcp_fixture();
    let repl_note = repl_server.note(Parameters(
        serde_json::from_value(json!({
            "work_ref": repl_ref,
            "text": "offline-replacement-fresh-reopen-sentinel"
        }))
        .unwrap(),
    ));
    assert_ne!(repl_note.is_error, Some(true), "{repl_note:?}");
    drop(repl_server);
    std::fs::copy(&repl_db, &database).expect("copy offline replacement db");
    std::fs::remove_file(&renamed).expect("remove renamed original db");

    let reopened = McpServer::new_read_only_with_actor_context(
        database,
        ProjectId("idle-read-cache".into()),
        "ro-actor".into(),
        SessionId("ro-session".into()),
        None,
        None,
    );
    let fresh = reopened.show(Parameters(
        serde_json::from_value(json!({ "work_ref": repl_ref, "notes": true })).unwrap(),
    ));
    assert_ne!(fresh.is_error, Some(true), "{fresh:?}");
    assert!(
        serde_json::to_string(&fresh.structured_content)
            .unwrap()
            .contains("offline-replacement-fresh-reopen-sentinel"),
        "{fresh:?}"
    );
    let old_gone = reopened.show(Parameters(
        serde_json::from_value(json!({ "work_ref": work_ref })).unwrap(),
    ));
    assert_eq!(
        old_gone.is_error,
        Some(true),
        "reopened server must not see old item from replaced DB: {old_gone:?}"
    );
}

//! An evaluation's open and write share one absolute deadline. Another opener
//! holds the store's open lock and then a writer holds its write lock; each
//! hold alone is shorter than the deadline. An evaluation submitted meanwhile
//! records once when the two holds end within it; with only a separate wait
//! per acquisition the writer still gets a full independent budget after the
//! open wait; and with the shared deadline it is refused at the deadline while
//! the write lock is still held, records nothing, and an identical resend after
//! the holds end records exactly once. The record, the session's registration
//! and a holder's focus commit together, so nothing waits between a recorded
//! evaluation and its answer.
//!
//! All tests drive `operation_deadline`'s deterministic test clock and channel
//! handoffs rather than wall-clock sleeps.

use std::rc::Rc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::budget::{claimed_root, service};
use super::*;
use crate::storage::OperationDeadlineScope;
use crate::storage::operation_deadline::{
    advance_test_clock, now as deadline_now, with_test_clock, with_wait_pause_hook,
};

/// Channel-controlled holder of the store's `.open-lock` sidecar and SQLite
/// write lock (`BEGIN IMMEDIATE`), releasing each lock only when signaled.
struct Blocker {
    release_open: Option<mpsc::Sender<()>>,
    open_released: mpsc::Receiver<()>,
    release_write: Option<mpsc::Sender<()>>,
    write_released: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Blocker {
    fn hold(database: &Path) -> Self {
        let sidecar = std::fs::canonicalize(database)
            .expect("store path")
            .with_added_extension("open-lock");
        let database = database.to_path_buf();
        let (held_tx, held_rx) = mpsc::channel();
        let (rel_open_tx, rel_open_rx) = mpsc::channel();
        let (open_done_tx, open_done_rx) = mpsc::channel();
        let (rel_write_tx, rel_write_rx) = mpsc::channel();
        let (write_done_tx, write_done_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            with_test_clock(|_| {
                let writer = rusqlite::Connection::open(&database).expect("blocking connection");
                writer
                    .busy_timeout(Duration::ZERO)
                    .expect("immediate admission");
                writer
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("hold the write lock");
                let lock = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&sidecar)
                    .expect("open lock sidecar");
                lock.lock().expect("hold the open lock");
                held_tx.send(()).expect("report both holds");
                let _ = rel_open_rx.recv();
                lock.unlock().expect("release the open lock");
                let _ = open_done_tx.send(());
                let _ = rel_write_rx.recv();
                writer
                    .execute_batch("ROLLBACK")
                    .expect("release the write lock");
                let _ = write_done_tx.send(());
            });
        });
        held_rx.recv().expect("both locks held");
        Self {
            release_open: Some(rel_open_tx),
            open_released: open_done_rx,
            release_write: Some(rel_write_tx),
            write_released: write_done_rx,
            thread: Some(thread),
        }
    }

    fn unlock_open(&mut self) {
        if let Some(tx) = self.release_open.take() {
            let _ = tx.send(());
            let _ = self.open_released.recv();
        }
    }

    fn unlock_write(&mut self) {
        if let Some(tx) = self.release_write.take() {
            let _ = tx.send(());
            let _ = self.write_released.recv();
        }
    }

    fn finish(mut self) {
        self.unlock_open();
        self.unlock_write();
        if let Some(thread) = self.thread.take() {
            thread.join().expect("blocker");
        }
    }
}

impl Drop for Blocker {
    fn drop(&mut self) {
        self.unlock_open();
        self.unlock_write();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Fixture {
    _directory: crate::test_support::TempHome,
    database: std::path::PathBuf,
    project: ProjectId,
    work_ref: String,
    input: WorkEvaluateInput,
}

fn fixture(name: &str) -> Fixture {
    fixture_with(name, &[AcceptanceEvaluationMode::SameSession])
}

fn fixture_with(name: &str, modes: &[AcceptanceEvaluationMode]) -> Fixture {
    with_test_clock(|_| {
        let directory = crate::test_support::temp_home().expect("temp directory");
        let database = directory.path().join("engram.sqlite3");
        let project = ProjectId(name.into());
        let (work_ref, basis, evidence) =
            claimed_root(&database, &project, vec!["the submission records".into()]);
        enable(&database, modes, 3);
        let input = evaluate_input(
            &work_ref,
            1,
            basis,
            vec![verdict(
                1,
                "pass",
                "judgment",
                &[evidence.as_str().to_owned()],
            )],
        );
        Fixture {
            _directory: directory,
            database,
            project,
            work_ref,
            input,
        }
    })
}

fn recorded(fixture: &Fixture) -> bool {
    recorded_in(&fixture.database, &fixture.project, &fixture.work_ref)
}

fn recorded_in(database: &Path, project: &ProjectId, work_ref: &str) -> bool {
    let store = SqliteStore::open(database).expect("store");
    let work = store
        .resolve_work_ref(project, work_ref)
        .expect("resolve")
        .work_id;
    store
        .acceptance_evaluation_status(work)
        .expect("status")
        .is_some()
}

/// What one submission did on the test clock: its result, when it began and
/// returned, its writer admission allowance, and each writer acquisition span.
struct Submitted {
    result: Result<WorkEvaluateResult, StoreError>,
    began: Instant,
    returned: Instant,
    last_allowance: Option<Duration>,
    writer_waits: Vec<(Instant, Instant)>,
}

/// Submits `fixture`'s evaluation through `service` with `before` run before
/// each writer acquisition.
fn submit_with(
    fixture: &Fixture,
    service: &LocalWorkService,
    deadline: Option<Duration>,
    before: impl FnMut() + 'static,
) -> Submitted {
    crate::storage::with_writer_admission_test_policy(None, before, || {
        let began = deadline_now();
        let _deadline = deadline.map(OperationDeadlineScope::lasting);
        let result = service.work_evaluate_on(&fixture.input, at(4));
        Submitted {
            result,
            began,
            returned: deadline_now(),
            last_allowance: crate::storage::last_writer_admission_allowance(),
            writer_waits: crate::storage::writer_admission_acquisitions(),
        }
    })
}

/// Submits through a service that has not opened the store yet, as each CLI
/// submission is.
fn submit(fixture: &Fixture, deadline: Option<Duration>) -> Submitted {
    let service = service(&fixture.database, &fixture.project);
    submit_with(fixture, &service, deadline, || {})
}

/// Each hold is shorter than this; the two together outlast it.
const DEADLINE: Duration = Duration::from_secs(6);
const OPEN_HOLD: Duration = Duration::from_millis(3_500);
const WRITE_HOLD: Duration = Duration::from_millis(4_500);

#[test]
fn holds_ending_within_the_shared_deadline_let_the_evaluation_record_once() {
    let fixture = fixture("evaluate-shared-deadline-within");
    let open_hold = Duration::from_millis(800);
    let write_hold = Duration::from_millis(1_000);
    with_test_clock(|start| {
        let blocker = Rc::new(std::cell::RefCell::new(Some(Blocker::hold(
            &fixture.database,
        ))));
        let hook_blocker = Rc::clone(&blocker);
        let open_at = start + open_hold;
        let write_at = open_at + write_hold;
        let submitted = with_wait_pause_hook(
            move |now| {
                let mut guard = hook_blocker.borrow_mut();
                if let Some(holder) = guard.as_mut() {
                    if now >= open_at {
                        holder.unlock_open();
                    }
                    if now >= write_at {
                        holder.unlock_write();
                    }
                }
            },
            || submit(&fixture, Some(DEADLINE)),
        );
        blocker.borrow_mut().take().expect("blocker").finish();
        let result = submitted
            .result
            .expect("the evaluation records once both holds end");
        assert!(!result.replayed);
        let (writer_began, writer_returned) = submitted.writer_waits[0];
        assert!(writer_began >= open_at);
        assert!(writer_returned >= write_at);
        assert!(submitted.returned < submitted.began + DEADLINE);
        assert!(recorded(&fixture));
    });
}

// Without a shared deadline, the open wait consumes OPEN_HOLD and the writer
// still receives a full independent DEADLINE allowance rather than the
// remaining balance of one shared deadline.
#[test]
fn separate_waits_each_within_the_limit_add_up_past_it() {
    let fixture = fixture("evaluate-shared-deadline-separate");
    with_test_clock(|start| {
        let blocker = Rc::new(std::cell::RefCell::new(Some(Blocker::hold(
            &fixture.database,
        ))));
        let pause_blocker = Rc::clone(&blocker);
        let open_at = start + OPEN_HOLD;
        let write_at = open_at + WRITE_HOLD;
        let svc = service(&fixture.database, &fixture.project);
        let submitted = crate::storage::operation_deadline::without_operation_deadlines(|| {
            crate::storage::with_store_lock_wait(DEADLINE, || {
                with_wait_pause_hook(
                    move |now| {
                        if now >= open_at
                            && let Some(holder) = pause_blocker.borrow_mut().as_mut()
                        {
                            holder.unlock_open();
                        }
                        if now >= write_at
                            && let Some(holder) = pause_blocker.borrow_mut().as_mut()
                        {
                            holder.unlock_write();
                        }
                    },
                    || submit_with(&fixture, &svc, None, || {}),
                )
            })
        });
        blocker.borrow_mut().take().expect("blocker").finish();
        let result = submitted.result.expect("each hold fits its own wait");
        assert!(!result.replayed);
        assert_eq!(submitted.last_allowance, Some(DEADLINE));
        let (writer_began, writer_returned) = submitted.writer_waits[0];
        assert_eq!(writer_began, open_at);
        assert_eq!(writer_returned, write_at);
        assert_eq!(submitted.returned, start + OPEN_HOLD + WRITE_HOLD);
        assert!(submitted.returned - submitted.began > DEADLINE);
        assert!(recorded(&fixture));
    });
}

#[test]
fn holds_outlasting_the_shared_deadline_refuse_at_it_and_record_nothing() {
    let fixture = fixture("evaluate-shared-deadline-past");
    with_test_clock(|start| {
        let blocker = Rc::new(std::cell::RefCell::new(Some(Blocker::hold(
            &fixture.database,
        ))));
        let hook_blocker = Rc::clone(&blocker);
        let open_at = start + OPEN_HOLD;
        let submitted = with_wait_pause_hook(
            move |now| {
                // Only release the open lock after OPEN_HOLD; keep the write
                // lock held past the shared DEADLINE until after submit returns.
                if now >= open_at
                    && let Some(holder) = hook_blocker.borrow_mut().as_mut()
                {
                    holder.unlock_open();
                }
            },
            || submit(&fixture, Some(DEADLINE)),
        );
        let refusal = submitted
            .result
            .expect_err("the evaluation is refused at the shared deadline");
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
                    elapsed_ms: 6_000,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    ..
                }
            ),
            "{refusal:?}"
        );
        let rendered = crate::store_error_value(&refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "begin_immediate");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "acquisition_not_started"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 6_000);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
        // The writer began after the open waited out OPEN_HOLD, received only
        // the remaining share of DEADLINE, and gave up at DEADLINE while the
        // write lock was still held.
        let (writer_began, writer_returned) = submitted.writer_waits[0];
        assert_eq!(writer_began, open_at);
        assert!(submitted.last_allowance.expect("allowance") <= DEADLINE.saturating_sub(OPEN_HOLD));
        assert_eq!(writer_returned, start + DEADLINE);
        assert_eq!(submitted.returned, start + DEADLINE);
        // Release the write lock only after the refusal has already returned.
        blocker.borrow_mut().take().expect("blocker").finish();
        // Nothing half-recorded: no evaluation exists after the refusal.
        assert!(!recorded(&fixture));
        // An identical resend records exactly once, and its repeat replays it.
        let first = submit(&fixture, Some(DEADLINE))
            .result
            .expect("the resend records");
        assert!(!first.replayed);
        let again = submit(&fixture, Some(DEADLINE))
            .result
            .expect("the repeat replays");
        assert!(again.replayed);
        assert_eq!(again.evaluation, first.evaluation);
    });
}

/// The item's id and the evaluating session's current focus.
fn focus(fixture: &Fixture) -> (String, Option<String>) {
    let store = SqliteStore::open(&fixture.database).expect("store");
    let work = store
        .resolve_work_ref(&fixture.project, &fixture.work_ref)
        .expect("resolve")
        .work_id
        .0
        .to_string();
    let focused = rusqlite::Connection::open(&fixture.database)
        .expect("reader")
        .query_row(
            "SELECT focused_work_id FROM work_session_state WHERE session_id = ?1",
            [super::budget::SESSION],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    (work, focused)
}

/// Another writer, connected ahead, that takes the store's write lock when
/// told to, reports that it holds it, and holds it until explicitly released.
struct Contender {
    go: std::cell::RefCell<Option<mpsc::Sender<()>>>,
    holding: mpsc::Receiver<()>,
    release: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Contender {
    fn connect(database: &Path) -> Self {
        let writer = rusqlite::Connection::open(database).expect("contending connection");
        writer
            .busy_timeout(Duration::ZERO)
            .expect("immediate admission");
        let (go, told) = mpsc::channel();
        let (reported, holding) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            with_test_clock(|_| {
                if told.recv().is_err() {
                    return;
                }
                writer
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("take the write lock");
                let _ = reported.send(());
                let _ = release_rx.recv();
                writer.execute_batch("ROLLBACK").expect("release");
            });
        });
        Self {
            go: std::cell::RefCell::new(Some(go)),
            holding,
            release: Some(release_tx),
            thread: Some(thread),
        }
    }

    /// Takes the lock now, returning once it is held.
    fn take(&self) {
        self.go
            .borrow_mut()
            .take()
            .expect("contender already taken")
            .send(())
            .expect("tell the contender");
        self.holding.recv().expect("the contender holds the lock");
    }

    fn release_and_join(mut self) {
        drop(self.go.borrow_mut().take());
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("contender");
        }
    }
}

impl Drop for Contender {
    fn drop(&mut self) {
        drop(self.go.borrow_mut().take());
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// A submission whose deadline has already passed when it reaches the writer
// is refused there even with the writer free: no write begins after the
// deadline, so nothing is recorded, and a resend records once.
#[test]
fn no_write_begins_after_the_deadline_even_with_the_writer_free() {
    let fixture = fixture("evaluate-shared-deadline-expired");
    with_test_clock(|_| {
        let submitted = submit(&fixture, Some(Duration::ZERO));
        let refusal = submitted
            .result
            .expect_err("a write is not begun after the deadline");
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 0,
                    budget_ms: 0,
                    ..
                }
            ),
            "{refusal:?}"
        );
        assert!(!recorded(&fixture));
        // Exercise writer admission's own entry guard directly with the writer
        // free and an already-expired operation window.
        let mut store = SqliteStore::open(&fixture.database).expect("store");
        let writer_refusal = {
            let _deadline = OperationDeadlineScope::lasting(Duration::from_secs(2));
            advance_test_clock(Duration::from_millis(2_500));
            store
                .touch_work_mutation_for_test()
                .expect_err("writer admission refuses an expired deadline even when free")
        };
        assert!(
            matches!(
                &writer_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
                    elapsed_ms: 2_500,
                    budget_ms: 2_000,
                    ..
                }
            ),
            "{writer_refusal:?}"
        );
        let rendered = crate::store_error_value(&writer_refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "begin_immediate");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "acquisition_not_started"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 2_500);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 2_000);
        let resent = submit(&fixture, Some(DEADLINE))
            .result
            .expect("the resend records");
        assert!(!resent.replayed);
        assert!(recorded(&fixture));
    });
}

// A submission admitted to the writer but whose deadline passes before its
// COMMIT is given back whole: nothing commits after the deadline, nothing is
// recorded, and a resend records once.
#[test]
fn nothing_commits_after_the_deadline() {
    let fixture = fixture_with(
        "evaluate-shared-deadline-commit",
        &[
            AcceptanceEvaluationMode::SameSession,
            AcceptanceEvaluationMode::IndependentSession,
        ],
    );
    let deadline = Duration::from_secs(1);
    with_test_clock(|_| {
        let mut settled = false;
        let fresh_session = process_default_session_at(41, at(4));
        let service = LocalWorkService::new_with_attribution(
            fixture.database.clone(),
            fixture.project.clone(),
            "evaluator".into(),
            fresh_session.clone(),
            Some("independent-eval".into()),
            None,
            WorkAttributionDefaults {
                actor: None,
                session: true,
            },
        );
        let mut input = fixture.input.clone();
        input.mode = "independent_session".into();
        let result = crate::storage::with_writer_settle_hook(
            move || {
                // The record's writes are made; advance the test clock past
                // the deadline before COMMIT.
                if !std::mem::replace(&mut settled, true) {
                    advance_test_clock(deadline + Duration::from_millis(200));
                }
            },
            || {
                let _deadline = OperationDeadlineScope::lasting(deadline);
                service.work_evaluate_on(&input, at(4))
            },
        );
        let refusal = result.expect_err("nothing commits after the deadline");
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::BeforeCommit,
                    elapsed_ms: 1_200,
                    budget_ms: 1_000,
                    ..
                }
            ),
            "{refusal:?}"
        );
        let rendered = crate::store_error_value(&refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "before_commit");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "rolled_back_before_commit"
        );
        assert_eq!(
            rendered["error"]["details"]["reason"],
            "busy_budget_exhausted"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 1_200);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 1_000);
        assert!(!recorded(&fixture));
        assert!(
            !SqliteStore::open(&fixture.database)
                .expect("store")
                .work_session_row_exists(&fixture.project, &fresh_session)
                .expect("session lookup"),
            "rolling back an expired commit must not leak a process-default session row"
        );
        let resent = {
            let _deadline = OperationDeadlineScope::lasting(DEADLINE);
            service
                .work_evaluate_on(&input, at(5))
                .expect("the resend records")
        };
        assert!(!resent.replayed);
        assert!(recorded(&fixture));
        assert!(
            SqliteStore::open(&fixture.database)
                .expect("store")
                .work_session_row_exists(&fixture.project, &fresh_session)
                .expect("session lookup"),
            "the committed resend registers the process-default session atomically"
        );
    });
}

// A same-session holder's evaluate word moves its focus in the record's own
// transaction. Another writer takes the write lock right after the commit that
// records the evaluation, before the answer is assembled, and holds it until
// after the word returns: the word answers, with the focus moved, while that
// lock is still held, since nothing is left to write once the record commits.
#[test]
fn a_writer_taking_the_lock_once_the_record_commits_does_not_hold_up_its_answer() {
    let fixture = fixture("evaluate-shared-deadline-after-record");
    let deadline = Duration::from_secs(2);
    with_test_clock(|_| {
        let contender = Rc::new(Contender::connect(&fixture.database));
        let after = Rc::clone(&contender);
        let (database, project, work_ref) = (
            fixture.database.clone(),
            fixture.project.clone(),
            fixture.work_ref.clone(),
        );
        let mut taken = false;
        let agent = crate::verbs::AgentVerbs::new(
            fixture.database.clone(),
            fixture.project.clone(),
            "agent".into(),
            SessionId(super::budget::SESSION.into()),
            Some("evaluate_shared_deadline_test".into()),
        );
        let input = &fixture.input;
        let request = crate::verbs::EvaluateInput {
            work_ref: Some(fixture.work_ref.clone()),
            mode: input.mode.clone(),
            acceptance_basis: input.acceptance_basis,
            evidence_basis: input.evidence_basis,
            verdicts: input.verdicts.clone(),
            attempt: None,
            source_id: None,
            model: None,
            execution_identity: None,
            parent_session: None,
            supersedes: None,
        };
        let answered = crate::storage::with_writer_commit_hook(
            || {},
            move || {
                // On the commit that leaves the evaluation recorded.
                if !taken && recorded_in(&database, &project, &work_ref) {
                    taken = true;
                    after.take();
                }
            },
            || {
                let _deadline = OperationDeadlineScope::lasting(deadline);
                agent.evaluate(request, at(4))
            },
        );
        // The word already answered while the contender still holds the lock.
        answered.expect("a recorded evaluation is answered, not refused");
        let Ok(contender) = Rc::try_unwrap(contender) else {
            panic!("the hook has finished with the contender");
        };
        contender.release_and_join();
        assert!(recorded(&fixture));
        let (item, focused) = focus(&fixture);
        assert_eq!(focused, Some(item));
    });
}

// An exact resend that owes nothing answers from its read, without the
// writer: another writer holding the lock until after the call returns does
// not hold it up, as it must not for a host resending after its own timeout.
#[test]
fn a_resend_that_owes_nothing_answers_while_another_writer_holds_the_lock() {
    let fixture = fixture_with(
        "evaluate-shared-deadline-replay",
        &[
            AcceptanceEvaluationMode::SameSession,
            AcceptanceEvaluationMode::IndependentSession,
        ],
    );
    let session = process_default_session_at(41, at(4));
    let process = || {
        LocalWorkService::new_with_attribution(
            fixture.database.clone(),
            fixture.project.clone(),
            "evaluator".into(),
            session.clone(),
            Some("evaluate_shared_deadline_test".into()),
            None,
            WorkAttributionDefaults {
                actor: None,
                session: true,
            },
        )
    };
    let mut input = fixture.input.clone();
    input.mode = "independent_session".into();
    with_test_clock(|_| {
        let first = process()
            .work_evaluate_on(&input, at(4))
            .expect("the evaluation records and registers the session");
        assert!(!first.replayed);
        let contender = Contender::connect(&fixture.database);
        contender.take();
        let resent = {
            let _deadline = OperationDeadlineScope::lasting(Duration::from_secs(1));
            process().work_evaluate_on(&input, at(5))
        };
        // Answered while the contender still holds the write lock.
        let resent = resent.expect("the resend answers the recorded evaluation");
        contender.release_and_join();
        assert!(resent.replayed);
        assert_eq!(resent.evaluation, first.evaluation);
    });
}

// A holder's exact resend through the evaluate word, once the first
// submission has recorded the evaluation and moved the holder's focus to the
// item, owes nothing: it answers from its read while another writer holds the
// lock until after the word returns.
#[test]
fn an_already_focused_holder_resend_answers_while_another_writer_holds_the_lock() {
    let fixture = fixture("evaluate-shared-deadline-holder-replay");
    let request = || {
        let input = &fixture.input;
        crate::verbs::EvaluateInput {
            work_ref: Some(fixture.work_ref.clone()),
            mode: input.mode.clone(),
            acceptance_basis: input.acceptance_basis,
            evidence_basis: input.evidence_basis,
            verdicts: input.verdicts.clone(),
            attempt: None,
            source_id: None,
            model: None,
            execution_identity: None,
            parent_session: None,
            supersedes: None,
        }
    };
    let agent = || {
        crate::verbs::AgentVerbs::new(
            fixture.database.clone(),
            fixture.project.clone(),
            "agent".into(),
            SessionId(super::budget::SESSION.into()),
            Some("evaluate_shared_deadline_test".into()),
        )
    };
    with_test_clock(|_| {
        agent()
            .evaluate(request(), at(4))
            .expect("the evaluation records and moves the holder's focus");
        let (item, focused) = focus(&fixture);
        assert_eq!(focused, Some(item));
        let contender = Contender::connect(&fixture.database);
        contender.take();
        let resent = {
            let _deadline = OperationDeadlineScope::lasting(Duration::from_secs(1));
            agent().evaluate(request(), at(5))
        };
        // Answered while the contender still holds the write lock.
        resent.expect("the resend answers the recorded evaluation");
        contender.release_and_join();
    });
}

// A concurrent call on the same service, as MCP words share one connection,
// holds that connection until after the call returns: the evaluation stops
// waiting for it at the deadline, records nothing, and records once it is
// submitted again.
#[test]
fn the_shared_connection_held_past_the_deadline_refuses_at_it() {
    let fixture = fixture("evaluate-shared-deadline-connection");
    let service = service(&fixture.database, &fixture.project);
    let deadline = Duration::from_secs(1);
    with_test_clock(|start| {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let submitted = std::thread::scope(|scope| {
            struct ReleaseOnDrop(Option<mpsc::Sender<()>>);
            impl Drop for ReleaseOnDrop {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }
            let service_ref = &service;
            let holder = scope.spawn(move || {
                with_test_clock(|_| {
                    let guard = service_ref
                        .lock_store_at(at(4))
                        .expect("the service's connection");
                    held_tx.send(()).expect("report the hold");
                    let _ = release_rx.recv();
                    drop(guard);
                });
            });
            let release_guard = ReleaseOnDrop(Some(release_tx));
            held_rx.recv().expect("the connection is held");
            let submitted = submit_with(&fixture, &service, Some(deadline), || {});
            // The evaluation already returned at the deadline while the holder
            // still holds the shared connection.
            drop(release_guard);
            holder.join().expect("holder");
            submitted
        });
        let refusal = submitted
            .result
            .expect_err("the evaluation stops waiting at the deadline");
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    elapsed_ms: 1_000,
                    budget_ms: 1_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    ..
                }
            ),
            "{refusal:?}"
        );
        let rendered = crate::store_error_value(&refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "store_open");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 1_000);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 1_000);
        assert_eq!(submitted.returned, start + deadline);
        assert_eq!(submitted.writer_waits.len(), 0);
        assert!(!recorded(&fixture));

        // A cold open whose open-lock wait exhausts the shared deadline also
        // reports structured `store_open` metadata and shared-window timing.
        let cold_blocker = Blocker::hold(&fixture.database);
        let cold_submitted = submit(&fixture, Some(DEADLINE));
        cold_blocker.finish();
        let cold_refusal = cold_submitted
            .result
            .expect_err("cold open held past deadline must refuse with store_open metadata");
        assert!(
            matches!(
                &cold_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    elapsed_ms: 6_000,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    ..
                }
            ),
            "{cold_refusal:?}"
        );
        let cold_rendered = crate::store_error_value(&cold_refusal);
        assert_eq!(cold_rendered["error"]["details"]["phase"], "store_open");
        assert_eq!(
            cold_rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(cold_rendered["error"]["details"]["elapsed_ms"], 6_000);
        assert_eq!(cold_rendered["error"]["details"]["budget_ms"], 6_000);
        assert_eq!(cold_submitted.writer_waits.len(), 0);
        assert!(!recorded(&fixture));

        let resent = submit_with(&fixture, &service, Some(deadline), || {})
            .result
            .expect("the resend records");
        assert!(!resent.replayed);
        assert!(recorded(&fixture));
    });
}

// Response assembly and focus-view capture run inside the committing
// transaction before COMMIT: even when a concurrent title-only revision
// advances the work item before BEGIN IMMEDIATE and the shared deadline
// expires (with another writer immediately acquiring BEGIN IMMEDIATE) right
// after COMMIT, the word answers cleanly with the exact committed title,
// revision, and evaluation without running any post-commit SQLite read.
#[test]
fn a_post_commit_expired_deadline_and_concurrent_title_edit_answer_atomically() {
    let fixture = fixture("evaluate-shared-deadline-post-commit-atomic");
    let database = fixture.database.clone();
    let project = fixture.project.clone();
    let work_ref = fixture.work_ref.clone();
    let agent = crate::verbs::AgentVerbs::new(
        fixture.database.clone(),
        fixture.project.clone(),
        "agent".into(),
        SessionId(super::budget::SESSION.into()),
        Some("evaluate-word".into()),
    );
    let request = crate::verbs::EvaluateInput {
        work_ref: Some(fixture.work_ref.clone()),
        mode: fixture.input.mode.clone(),
        acceptance_basis: fixture.input.acceptance_basis,
        evidence_basis: fixture.input.evidence_basis,
        verdicts: fixture.input.verdicts.clone(),
        attempt: Some("post-commit-atomic-attempt".into()),
        source_id: None,
        model: None,
        execution_identity: None,
        parent_session: None,
        supersedes: None,
    };
    let deadline = Duration::from_secs(6);
    let edited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let edited_hook = std::sync::Arc::clone(&edited);
    let contender_db = fixture.database.clone();
    let held_after_commit =
        std::sync::Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
    let held_hook = std::sync::Arc::clone(&held_after_commit);
    let updated_title = "Updated title during evaluation";
    let after_commit_title = "Post-commit title that evaluation must not read";
    let after_commit_db = fixture.database.clone();
    let after_commit_proj = fixture.project.clone();
    let after_commit_ref = fixture.work_ref.clone();
    with_test_clock(|_| {
        let _scope = OperationDeadlineScope::lasting(deadline);
        let receipt = crate::storage::with_writer_commit_hook(
            move || {
                if edited_hook.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    return;
                }
                let db = database.clone();
                let proj = project.clone();
                let wref = work_ref.clone();
                std::thread::spawn(move || {
                    with_test_clock(|_| {
                        let mut store = SqliteStore::open(&db).expect("store for title edit");
                        let item = store.resolve_work_ref(&proj, &wref).expect("resolve item");
                        let claim = store
                            .current_work_claim_for_item(&item)
                            .expect("claim lookup")
                            .expect("active claim");
                        store
                            .revise_work(
                                &crate::ReviseWorkRequest {
                                    work_id: item.work_id,
                                    expected_revision: item.revision,
                                    patch: crate::domain::WorkRevisionPatch {
                                        title: Some(updated_title.into()),
                                        ..Default::default()
                                    },
                                    authority: crate::domain::WorkPlanningAuthority::Claim {
                                        run_id: claim.run_id,
                                        holder: claim.holder.clone(),
                                        claim_id: claim.claim_id,
                                        claim_fence: claim.fence,
                                    },
                                    actor: crate::domain::ActorContext {
                                        actor_id: "agent".into(),
                                        actor_kind: "test_agent".into(),
                                        assurance: crate::domain::AssuranceLevel::Asserted,
                                        run_id: Some(claim.run_id.0.to_string()),
                                        session_id: Some(claim.holder),
                                        source_tool: Some("evaluate_title_edit_test".into()),
                                        source_skill: None,
                                        provenance_chain: Vec::new(),
                                        reason: "concurrent title-only edit".into(),
                                    },
                                    idempotency_key: "concurrent-title-edit".into(),
                                    updated_at: at(3),
                                },
                                &DevelopmentNoopRedactor,
                            )
                            .expect("title-only revision preserves acceptance basis");
                    });
                })
                .join()
                .expect("title-edit thread");
            },
            move || {
                advance_test_clock(deadline + Duration::from_secs(1));
                // Commit a distinguishable post-commit title edit before
                // evaluate returns: any post-commit SQLite refresh would see
                // `after_commit_title` and the higher work revision.
                let db = after_commit_db.clone();
                let proj = after_commit_proj.clone();
                let wref = after_commit_ref.clone();
                std::thread::spawn(move || {
                    with_test_clock(|_| {
                        let mut store = SqliteStore::open(&db).expect("store for post-commit edit");
                        let item = store.resolve_work_ref(&proj, &wref).expect("resolve item");
                        let claim = store
                            .current_work_claim_for_item(&item)
                            .expect("claim lookup")
                            .expect("active claim");
                        store
                            .revise_work(
                                &crate::ReviseWorkRequest {
                                    work_id: item.work_id,
                                    expected_revision: item.revision,
                                    patch: crate::domain::WorkRevisionPatch {
                                        title: Some(after_commit_title.into()),
                                        ..Default::default()
                                    },
                                    authority: crate::domain::WorkPlanningAuthority::Claim {
                                        run_id: claim.run_id,
                                        holder: claim.holder.clone(),
                                        claim_id: claim.claim_id,
                                        claim_fence: claim.fence,
                                    },
                                    actor: crate::domain::ActorContext {
                                        actor_id: "agent".into(),
                                        actor_kind: "test_agent".into(),
                                        assurance: crate::domain::AssuranceLevel::Asserted,
                                        run_id: Some(claim.run_id.0.to_string()),
                                        session_id: Some(claim.holder),
                                        source_tool: Some("evaluate_post_commit_edit_test".into()),
                                        source_skill: None,
                                        provenance_chain: Vec::new(),
                                        reason: "post-commit distinguishable title edit".into(),
                                    },
                                    idempotency_key: "post-commit-title-edit".into(),
                                    updated_at: at(5),
                                },
                                &DevelopmentNoopRedactor,
                            )
                            .expect("post-commit title edit commits");
                    });
                })
                .join()
                .expect("post-commit edit thread");
                let conn = rusqlite::Connection::open(&contender_db).expect("post-commit writer");
                conn.busy_timeout(Duration::ZERO)
                    .expect("immediate admission");
                conn.execute_batch("BEGIN IMMEDIATE")
                    .expect("hold write lock immediately after commit");
                *held_hook.lock().expect("lock") = Some(conn);
            },
            || agent.evaluate(request, at(4)),
        );
        if let Some(conn) = held_after_commit.lock().expect("lock").take() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        let receipt = receipt.expect(
            "an expired deadline and immediate writer lock after commit must still return the atomic response",
        );
        assert!(recorded(&fixture));
        let store = SqliteStore::open(&fixture.database).expect("store");
        let committed_item = store
            .resolve_work_ref(&fixture.project, &fixture.work_ref)
            .expect("resolve");
        let expected_eval = store
            .acceptance_evaluation_status(committed_item.work_id)
            .expect("status")
            .expect("recorded evaluation")
            .evaluation;
        assert_eq!(committed_item.title, after_commit_title);
        let pre_commit_revision = committed_item.revision - 1;
        assert_eq!(
            receipt.value["evaluation"]["evaluation"].as_str(),
            Some(expected_eval.as_str())
        );
        assert_eq!(
            receipt.value["evaluation"]["replayed"],
            serde_json::json!(false)
        );
        assert_eq!(receipt.value["evaluation"]["passed"], serde_json::json!(1));
        assert_eq!(
            receipt.value["work"]["title"].as_str(),
            Some(updated_title),
            "atomic pre-commit assembly must reflect the pre-commit title edit and ignore post-commit writes"
        );
        assert_eq!(
            receipt.value["work"]["revision"],
            serde_json::json!(pre_commit_revision),
            "atomic pre-commit assembly must match the committing transaction's work revision"
        );
    });
}

// Even when a resend would answer purely from a read-only replay snapshot with
// no SQLite contention, an exhausted shared operation deadline refuses both
// before entering the probe and when the clock expires during response
// assembly, carrying read-only replay phase and certainty metadata.
#[test]
fn an_already_focused_resend_refuses_when_the_shared_deadline_has_expired() {
    let fixture = fixture("evaluate-shared-deadline-expired-replay");
    with_test_clock(|_| {
        let first = submit(&fixture, Some(DEADLINE))
            .result
            .expect("initial evaluation records");
        assert!(!first.replayed);
        let (work_id, focused) = focus(&fixture);
        assert_eq!(
            focused.as_deref(),
            Some(work_id.as_str()),
            "precondition: holder must already be focused so resend is purely read-only"
        );
        let evaluator = service(&fixture.database, &fixture.project);
        // 1. Entry guard: budget already spent before entering the replay snapshot.
        let entry_refusal = {
            let _deadline = OperationDeadlineScope::lasting(Duration::ZERO);
            evaluator
                .work_evaluate_on(&fixture.input, at(5))
                .expect_err(
                    "read-only replay must refuse when the shared deadline is already spent",
                )
        };
        assert!(
            matches!(
                &entry_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    ..
                }
            ),
            "{entry_refusal:?}"
        );
        let entry_rendered = crate::store_error_value(&entry_refusal);
        assert_eq!(
            entry_rendered["error"]["details"]["phase"],
            "read_only_replay"
        );
        assert_eq!(
            entry_rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(entry_rendered["error"]["details"]["elapsed_ms"], 0);
        assert_eq!(entry_rendered["error"]["details"]["budget_ms"], 0);
        // 2. Post-assembly guard: budget expires during read-only response assembly.
        let post_refusal = super::super::with_after_replay_response_hook(
            || advance_test_clock(DEADLINE + Duration::from_secs(1)),
            || {
                let _deadline = OperationDeadlineScope::lasting(DEADLINE);
                evaluator
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err("read-only replay must refuse if deadline expires during assembly")
            },
        );
        assert!(
            matches!(
                &post_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 7_000,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{post_refusal:?}"
        );
        let post_rendered = crate::store_error_value(&post_refusal);
        assert_eq!(
            post_rendered["error"]["details"]["phase"],
            "read_only_replay"
        );
        assert_eq!(
            post_rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(post_rendered["error"]["details"]["elapsed_ms"], 7_000);
        assert_eq!(post_rendered["error"]["details"]["budget_ms"], 6_000);
    });
}

// If the shared operation deadline expires during source/evidence measurement,
// storage refuses immediately with BusyBudgetExhausted before starting the
// post-measurement replay probe or writer admission.
#[test]
fn deadline_expired_after_measurement_skips_post_probe_and_writer() {
    let fixture = fixture("evaluate-shared-deadline-expired-after-measure");
    let evaluator = service(&fixture.database, &fixture.project);
    let deadline = Duration::from_secs(6);
    with_test_clock(|_| {
        let submitted = crate::storage::with_after_measurement_hook(
            move || advance_test_clock(deadline + Duration::from_secs(1)),
            || submit_with(&fixture, &evaluator, Some(deadline), || {}),
        );
        let refusal = submitted
            .result
            .expect_err("spent budget after measurement must refuse before post-probe/writer");
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::SourceRead,
                    elapsed_ms: 7_000,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{refusal:?}"
        );
        let rendered = crate::store_error_value(&refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "source_read");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 7_000);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
        assert_eq!(submitted.writer_waits.len(), 0);
        assert!(!recorded(&fixture));
    });
}

// If an exact duplicate commits during source measurement while an unrelated
// third connection then takes the SQLite write lock, the post-measurement
// replay probe recovers the durable receipt immediately without entering
// writer admission or waiting out the deadline.
#[test]
fn a_duplicate_committed_during_measurement_replays_without_waiting_for_the_writer() {
    let fixture = fixture("evaluate-shared-deadline-post-measure-replay");
    let deadline = Duration::from_secs(6);
    let database = fixture.database.clone();
    let project = fixture.project.clone();
    let input = fixture.input.clone();
    let held_writer = std::sync::Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
    let committed_id = std::sync::Arc::new(std::sync::Mutex::new(None::<ObjectId>));
    let held_writer_hook = std::sync::Arc::clone(&held_writer);
    let committed_id_hook = std::sync::Arc::clone(&committed_id);
    with_test_clock(|start| {
        let evaluator = service(&fixture.database, &fixture.project);
        let submitted = crate::storage::with_after_measurement_hook(
            move || {
                // Commit the exact duplicate on a separate thread and
                // connection before Request A reaches writer admission.
                let peer_database = database.clone();
                let peer_project = project.clone();
                let peer_input = input.clone();
                let peer_result = std::thread::spawn(move || {
                    with_test_clock(|_| {
                        let peer = service(&peer_database, &peer_project);
                        peer.work_evaluate_on(&peer_input, at(4))
                            .expect("peer duplicate commits during measurement")
                    })
                })
                .join()
                .expect("peer thread");
                assert!(!peer_result.replayed);
                *committed_id_hook.lock().expect("id lock") = Some(peer_result.evaluation);
                // Now have a third connection hold the SQLite write lock for
                // the rest of Request A's call.
                let third = rusqlite::Connection::open(&database).expect("third connection");
                third
                    .busy_timeout(Duration::ZERO)
                    .expect("immediate admission");
                third
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("hold third writer lock");
                *held_writer_hook.lock().expect("writer lock") = Some(third);
            },
            || submit_with(&fixture, &evaluator, Some(deadline), || {}),
        );
        // Release the third connection's write lock after Request A answered.
        if let Some(third) = held_writer.lock().expect("writer lock").take() {
            let _ = third.execute_batch("ROLLBACK");
        }
        let result = submitted
            .result
            .expect("post-measurement replay must answer without waiting for the writer");
        assert!(result.replayed);
        assert_eq!(
            Some(result.evaluation),
            *committed_id.lock().expect("id lock")
        );
        assert_eq!(submitted.writer_waits.len(), 0);
        assert_eq!(submitted.returned, start);
    });
}

// Connection-scoped busy-handler bookkeeping must not leak across distinct
// SqliteStore connections on the same thread, including when two live wait
// tokens are interleaved and dropped out of order: each store preserves and
// restores its own distinct ordinary busy timeout and keeps its active
// clock-read deadline intact under the deterministic test clock.
#[test]
fn a_second_connection_inside_a_deadline_scope_keeps_its_own_busy_timeout() {
    let fixture = fixture("evaluate-shared-deadline-distinct-connections");
    let mut store_a = crate::storage::with_store_lock_wait(Duration::from_millis(1234), || {
        SqliteStore::open(&fixture.database).expect("store A")
    });
    let mut store_b = crate::storage::with_store_lock_wait(Duration::from_millis(2345), || {
        SqliteStore::open(&fixture.database).expect("store B")
    });
    let first_timeout = store_a.busy_timeout_ms().expect("store A busy_timeout");
    let second_timeout = store_b.busy_timeout_ms().expect("store B busy_timeout");
    assert_eq!(first_timeout, 1234);
    assert_eq!(second_timeout, 2345);
    with_test_clock(|start| {
        let deadline = Duration::from_secs(6);
        let _deadline = OperationDeadlineScope::lasting(deadline);
        assert_eq!(crate::storage::copy_scope_depth(), 0);
        let token_a = store_a
            .enter_operation_deadline_wait()
            .expect("enter scope on store A")
            .expect("deadline active");
        assert_eq!(crate::storage::copy_scope_depth(), 1);
        // Acquire and commit a write transaction on distinct store B (without
        // its own token) while store A holds its operation-deadline wait token.
        store_b
            .touch_work_mutation_for_test()
            .expect("store B write tx");
        assert_eq!(
            store_b
                .busy_timeout_ms()
                .expect("store B busy_timeout kept"),
            second_timeout
        );
        // Interleave a live wait token on store B over store A's token and run
        // a write transaction on store A: store A must keep its clock-read
        // handler installed (PRAGMA busy_timeout == 0) and preserve its own
        // saved timeout rather than inheriting B's or dropping to 0.
        let token_b = store_b
            .enter_operation_deadline_wait()
            .expect("enter scope on store B")
            .expect("deadline active");
        assert_eq!(crate::storage::copy_scope_depth(), 2);
        store_a
            .touch_work_mutation_for_test()
            .expect("store A write tx under interleaved token B");
        assert_eq!(
            store_a
                .busy_timeout_ms()
                .expect("store A keeps clock-read handler mid-scope"),
            0
        );
        // Drop store A's token FIRST (out of order). Store A restores its own
        // distinct timeout while store B's scope stays live (depth 1) and
        // waits for store B's exact saved 2345 ms timeout against a real SQLite
        // writer lock.
        store_a.leave_operation_deadline_wait(token_a);
        assert_eq!(crate::storage::copy_scope_depth(), 1);
        assert_eq!(
            store_a
                .busy_timeout_ms()
                .expect("store A busy_timeout restored"),
            first_timeout
        );
        assert_eq!(
            store_b
                .busy_timeout_ms()
                .expect("store B keeps clock-read handler after A drops"),
            0
        );
        let blocker = rusqlite::Connection::open(&fixture.database).expect("blocker");
        blocker
            .busy_timeout(Duration::ZERO)
            .expect("immediate admission");
        blocker
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold writer lock");
        let refusal = store_b
            .touch_work_mutation_for_test()
            .expect_err("store B waits for its own saved timeout then refuses busy");
        assert!(matches!(
            refusal,
            StoreError::WorkWriterAdmissionRefused {
                reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                ..
            }
        ));
        assert_eq!(deadline_now(), start + Duration::from_millis(2345));
        assert_eq!(
            store_b
                .busy_timeout_ms()
                .expect("store B keeps clock-read handler after refused write"),
            0
        );
        blocker.execute_batch("ROLLBACK").expect("release lock");
        // Leaving store B restores B's distinct timeout and leaves zero active
        // scopes (A's dropped scope is never resurrected).
        store_b.leave_operation_deadline_wait(token_b);
        assert_eq!(crate::storage::copy_scope_depth(), 0);
    });
    assert_eq!(
        store_a
            .busy_timeout_ms()
            .expect("store A busy_timeout after"),
        first_timeout
    );
    assert_eq!(
        store_b
            .busy_timeout_ms()
            .expect("store B busy_timeout after"),
        second_timeout
    );
}

// If an exact resend sees holder focus owed on its initial probe, and the item
// completes and reopens (starting a new run and ending the old claim) before
// replay settlement runs while an unrelated writer holds SQLite, the pinned
// settlement probe finds the committed attempt on its original run, observes
// that no obligation remains owed, and returns the replay without waiting for
// the writer.
#[test]
fn a_replay_whose_run_completes_and_reopens_before_settlement_replays_without_waiting_for_the_writer()
 {
    let fixture = fixture("evaluate-shared-deadline-reopen-before-settle");
    let evaluator = service(&fixture.database, &fixture.project);
    let database = fixture.database.clone();
    let project = fixture.project.clone();
    let work_ref = fixture.work_ref.clone();
    let held_writer = std::sync::Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
    let held_writer_hook = std::sync::Arc::clone(&held_writer);
    let deadline = Duration::from_secs(6);
    with_test_clock(|start| {
        let first = evaluator
            .work_evaluate_on(&fixture.input, at(4))
            .expect("initial evaluation commits");
        assert!(!first.replayed);
        // Move the holder's focus to a second item while keeping the first item's
        // claim active, so the resend's initial probe observes `focus_owed = true`.
        let other = proposed_root(
            evaluator
                .work_propose(root_input("other focused item", "other-add"), at(5))
                .expect("add other item"),
        );
        evaluator
            .work_update_on(
                Some(&other.short_ref),
                WorkUpdateInput::Claim {
                    ttl_seconds: Some(3_600),
                    recovery_reason: None,
                    idempotency_key: "other-claim".into(),
                },
                at(6),
            )
            .expect("claim other item to move holder focus");
        let submitted = super::super::with_before_replay_settle_hook(
            move || {
                // Complete and reopen the item on a separate thread and
                // connection so a new run becomes active and the old claim ends.
                let peer_db = database.clone();
                let peer_project = project.clone();
                let peer_ref = work_ref.clone();
                std::thread::spawn(move || {
                    with_test_clock(|_| {
                        let peer = service(&peer_db, &peer_project);
                        let completed = peer
                            .work_complete_on(
                                Some(&peer_ref),
                                completion_input("done before reopen", "complete-before-reopen"),
                                at(7),
                            )
                            .expect("complete evaluated item");
                        assert!(matches!(
                            completed,
                            crate::work_service::WorkCompleteResult::Completed(_)
                        ));
                        let mut store = SqliteStore::open(&peer_db).expect("store for reopen");
                        let item = store
                            .resolve_work_ref(&peer_project, &peer_ref)
                            .expect("resolve completed item");
                        store
                            .reopen_work(
                                &crate::ReopenWorkRequest {
                                    work_id: item.work_id,
                                    expected_work_revision: item.revision,
                                    reason: "reopen before replay settlement".into(),
                                    actor: crate::domain::ActorContext {
                                        actor_id: "agent".into(),
                                        actor_kind: "test_agent".into(),
                                        assurance: crate::domain::AssuranceLevel::Asserted,
                                        run_id: None,
                                        session_id: Some(SessionId(super::budget::SESSION.into())),
                                        source_tool: Some("evaluate_reopen_test".into()),
                                        source_skill: None,
                                        provenance_chain: Vec::new(),
                                        reason: "reopen before replay settlement".into(),
                                    },
                                    idempotency_key: "reopen-before-settle".into(),
                                    reopened_at: at(8),
                                },
                                &DevelopmentNoopRedactor,
                            )
                            .expect("reopen item onto a new run");
                    });
                })
                .join()
                .expect("complete+reopen thread");
                // Now hold SQLite's write lock on a third connection while
                // settlement runs.
                let third = rusqlite::Connection::open(&database).expect("third connection");
                third
                    .busy_timeout(Duration::ZERO)
                    .expect("immediate admission");
                third
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("hold third writer lock");
                *held_writer_hook.lock().expect("writer lock") = Some(third);
            },
            || submit_with(&fixture, &evaluator, Some(deadline), || {}),
        );
        if let Some(third) = held_writer.lock().expect("writer lock").take() {
            let _ = third.execute_batch("ROLLBACK");
        }
        let replayed = submitted
            .result
            .expect("pinned settlement probe must answer the replay without waiting");
        assert!(replayed.replayed);
        assert_eq!(replayed.evaluation, first.evaluation);
        assert_eq!(submitted.writer_waits.len(), 0);
        assert_eq!(submitted.returned, start);
    });
}

// If Request A misses its last read-only replay probe on run R, and before A
// acquires BEGIN IMMEDIATE another request commits the identical attempt on R
// and completes+reopens the item onto R2, the writer-side replay lookup checks
// the pinned run R first and returns the durable replay instead of refusing
// that the active run changed.
#[test]
fn a_duplicate_committed_and_reopened_before_writer_admission_replays_in_transaction() {
    let fixture = fixture("evaluate-shared-deadline-reopen-before-writer");
    let evaluator = service(&fixture.database, &fixture.project);
    let database = fixture.database.clone();
    let project = fixture.project.clone();
    let work_ref = fixture.work_ref.clone();
    let input = fixture.input.clone();
    let committed_id = std::sync::Arc::new(std::sync::Mutex::new(None::<ObjectId>));
    let committed_id_hook = std::sync::Arc::clone(&committed_id);
    let mut fired = false;
    let deadline = Duration::from_secs(6);
    with_test_clock(|_| {
        let submitted = submit_with(&fixture, &evaluator, Some(deadline), move || {
            if fired {
                return;
            }
            fired = true;
            let peer_db = database.clone();
            let peer_project = project.clone();
            let peer_ref = work_ref.clone();
            let peer_input = input.clone();
            let peer_eval = std::thread::spawn(move || {
                with_test_clock(|_| {
                    let peer = service(&peer_db, &peer_project);
                    let first = peer
                        .work_evaluate_on(&peer_input, at(4))
                        .expect("peer duplicate commits on run R");
                    assert!(!first.replayed);
                    let completed = peer
                        .work_complete_on(
                            Some(&peer_ref),
                            completion_input("done before reopen", "complete-before-writer-reopen"),
                            at(5),
                        )
                        .expect("complete evaluated item");
                    assert!(matches!(
                        completed,
                        crate::work_service::WorkCompleteResult::Completed(_)
                    ));
                    let mut store = SqliteStore::open(&peer_db).expect("store for reopen");
                    let item = store
                        .resolve_work_ref(&peer_project, &peer_ref)
                        .expect("resolve completed item");
                    store
                        .reopen_work(
                            &crate::ReopenWorkRequest {
                                work_id: item.work_id,
                                expected_work_revision: item.revision,
                                reason: "reopen before writer admission".into(),
                                actor: crate::domain::ActorContext {
                                    actor_id: "agent".into(),
                                    actor_kind: "test_agent".into(),
                                    assurance: crate::domain::AssuranceLevel::Asserted,
                                    run_id: None,
                                    session_id: Some(SessionId(super::budget::SESSION.into())),
                                    source_tool: Some("evaluate_reopen_writer_test".into()),
                                    source_skill: None,
                                    provenance_chain: Vec::new(),
                                    reason: "reopen before writer admission".into(),
                                },
                                idempotency_key: "reopen-before-writer".into(),
                                reopened_at: at(6),
                            },
                            &DevelopmentNoopRedactor,
                        )
                        .expect("reopen item onto run R2");
                    first.evaluation
                })
            })
            .join()
            .expect("peer commit+reopen thread");
            *committed_id_hook.lock().expect("id lock") = Some(peer_eval);
        });
        let replayed = submitted
            .result
            .expect("writer-side pinned replay must answer the committed duplicate");
        assert!(replayed.replayed);
        assert_eq!(
            Some(replayed.evaluation),
            *committed_id.lock().expect("id lock")
        );
    });
}

// When replay settlement's writer admission fails busy while shared deadline
// budget remains, the read-only fallback recheck returns the original writer
// refusal if an obligation is still owed, and preserves a structured
// ReadOnlyReplay expiry if a peer settled the obligation and response assembly
// then crosses the shared deadline.
#[test]
fn transient_busy_fallback_preserves_replay_expiry_and_keeps_original_error_on_miss() {
    let fixture = fixture("evaluate-shared-deadline-fallback-recheck");
    let deadline = Duration::from_secs(6);
    let short_lock_wait = Duration::from_millis(500);
    with_test_clock(|_| {
        let seed_eval = service(&fixture.database, &fixture.project);
        let first = seed_eval
            .work_evaluate_on(&fixture.input, at(4))
            .expect("initial evaluation commits");
        assert!(!first.replayed);
        // Move the holder's focus onto a second item so `focus_owed == true`.
        let other = proposed_root(
            seed_eval
                .work_propose(
                    root_input("other focused item", "fallback-other-add"),
                    at(5),
                )
                .expect("add other item"),
        );
        seed_eval
            .work_update_on(
                Some(&other.short_ref),
                WorkUpdateInput::Claim {
                    ttl_seconds: Some(3_600),
                    recovery_reason: None,
                    idempotency_key: "fallback-other-claim".into(),
                },
                at(6),
            )
            .expect("claim other item to move holder focus");

        // Case 1: obligation remains owed during the fallback recheck ->
        // original BeginImmediate writer error (500 ms acquisition slice) stands.
        let evaluator_miss = service(&fixture.database, &fixture.project);
        let contender = Contender::connect(&fixture.database);
        contender.take();
        let miss_refusal = crate::storage::with_store_lock_wait(short_lock_wait, || {
            let _deadline = OperationDeadlineScope::lasting(deadline);
            evaluator_miss
                .work_evaluate_on(&fixture.input, at(7))
                .expect_err("writer busy while obligation still owed must return original error")
        });
        contender.release_and_join();
        assert!(
            matches!(
                &miss_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
                    elapsed_ms: 500,
                    budget_ms: 500,
                    ..
                }
            ),
            "{miss_refusal:?}"
        );

        // Case 2: peer settles focus right before writer admission and a third
        // connection holds the write lock so BEGIN IMMEDIATE fails busy at 500 ms;
        // the read-only fallback recheck finds nothing owed and expires during
        // response assembly -> preserves structured ReadOnlyReplay expiry.
        let evaluator_hit = service(&fixture.database, &fixture.project);
        let database = fixture.database.clone();
        let project = fixture.project.clone();
        let peer_input = fixture.input.clone();
        let held_writer = std::sync::Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
        let held_writer_hook = std::sync::Arc::clone(&held_writer);
        let mut fired = false;
        let hit_refusal = crate::storage::with_store_lock_wait(short_lock_wait, || {
            super::super::with_after_replay_response_hook(
                move || advance_test_clock(deadline + Duration::from_secs(1)),
                || {
                    submit_with(&fixture, &evaluator_hit, Some(deadline), move || {
                        if fired {
                            return;
                        }
                        fired = true;
                        let peer_db = database.clone();
                        let peer_project = project.clone();
                        let input = peer_input.clone();
                        std::thread::spawn(move || {
                            with_test_clock(|_| {
                                let peer = service(&peer_db, &peer_project);
                                let replayed = peer
                                    .work_evaluate_on(&input, at(7))
                                    .expect("peer settles owed focus");
                                assert!(replayed.replayed);
                            });
                        })
                        .join()
                        .expect("peer settle thread");
                        let third = rusqlite::Connection::open(&database).expect("third writer");
                        third
                            .busy_timeout(Duration::ZERO)
                            .expect("immediate admission");
                        third
                            .execute_batch("BEGIN IMMEDIATE")
                            .expect("hold write lock");
                        *held_writer_hook.lock().expect("writer lock") = Some(third);
                    })
                    .result
                    .expect_err("fallback replay expiry must be preserved")
                },
            )
        });
        if let Some(third) = held_writer.lock().expect("writer lock").take() {
            let _ = third.execute_batch("ROLLBACK");
        }
        assert!(
            matches!(
                &hit_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 7_500,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{hit_refusal:?}"
        );
        let rendered = crate::store_error_value(&hit_refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "read_only_replay");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 7_500);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
    });
}

// When a native SQLite busy error (including an extended code such as
// SQLITE_BUSY_RECOVERY) exhausts the shared operation deadline inside an early
// or settlement read-only replay snapshot, the refusal maps to
// `read_only_replay` with shared-window timing while preserving the exact
// native primary and extended SQLite codes.
#[test]
fn expired_native_replay_busy_preserves_extended_code_and_shared_timing() {
    with_test_clock(|_| {
        let deadline = Duration::from_secs(6);
        let native_recovery = || {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::DatabaseBusy,
                    extended_code: rusqlite::ffi::SQLITE_BUSY_RECOVERY,
                },
                Some("database is locked (recovery)".into()),
            ))
        };
        // Before expiry, the mapper leaves the raw SQLite error untouched.
        let scope = OperationDeadlineScope::lasting(deadline);
        let unmapped = crate::storage::map_expired_phase_error(
            crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
            native_recovery(),
        );
        assert!(matches!(unmapped, StoreError::Sqlite(_)), "{unmapped:?}");

        // Once the shared window expires, the mapper converts native busy into
        // `ReadOnlyReplay` or `SourceRead` with shared timing and exact
        // extended code 261.
        advance_test_clock(deadline + Duration::from_millis(250));
        let mapped = crate::storage::map_expired_phase_error(
            crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
            native_recovery(),
        );
        assert!(
            matches!(
                &mapped,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY_RECOVERY),
                    ..
                }
            ),
            "{mapped:?}"
        );
        let rendered = crate::store_error_value(&mapped);
        assert_eq!(rendered["error"]["details"]["phase"], "read_only_replay");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 6_250);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
        assert_eq!(
            rendered["error"]["details"]["sqlite_primary_code"],
            rusqlite::ffi::SQLITE_BUSY
        );
        assert_eq!(
            rendered["error"]["details"]["sqlite_extended_code"],
            rusqlite::ffi::SQLITE_BUSY_RECOVERY
        );

        let source_mapped = crate::storage::map_expired_phase_error(
            crate::storage::WorkWriterAdmissionPhase::SourceRead,
            native_recovery(),
        );
        let source_rendered = crate::store_error_value(&source_mapped);
        assert_eq!(source_rendered["error"]["details"]["phase"], "source_read");
        assert_eq!(
            source_rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(
            source_rendered["error"]["details"]["sqlite_extended_code"],
            rusqlite::ffi::SQLITE_BUSY_RECOVERY
        );
        drop(scope);

        // End-to-end production caller check: inject native SQLITE_BUSY_RECOVERY
        // at `evaluate.rs`'s early read-only replay snapshot boundary, first
        // before expiry (must pass raw SQLite error through) and then with the
        // shared clock expired (must map to `read_only_replay` preserving
        // extended code 261 and exact shared-window timing).
        let fixture = fixture("evaluate-shared-deadline-native-replay-busy");
        let evaluator = service(&fixture.database, &fixture.project);
        let first = evaluator
            .work_evaluate_on(&fixture.input, at(4))
            .expect("seed evaluation");
        assert!(!first.replayed);

        let pre_expiry = crate::storage::with_replay_probe_error_hook(
            move || Some(native_recovery()),
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                evaluator
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err("non-expired native replay busy passes through raw SQLite error")
            },
        );
        assert!(
            matches!(
                &pre_expiry,
                StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                    if error.extended_code == rusqlite::ffi::SQLITE_BUSY_RECOVERY
            ),
            "{pre_expiry:?}"
        );

        let live_refusal = crate::storage::with_replay_probe_error_hook(
            move || {
                advance_test_clock(deadline + Duration::from_millis(250));
                Some(native_recovery())
            },
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                evaluator
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err("expired native replay busy must map through production caller")
            },
        );
        assert!(
            matches!(
                &live_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY_RECOVERY),
                    ..
                }
            ),
            "{live_refusal:?}"
        );
        let live_rendered = crate::store_error_value(&live_refusal);
        assert_eq!(
            live_rendered["error"]["details"]["phase"],
            "read_only_replay"
        );
        assert_eq!(
            live_rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(live_rendered["error"]["details"]["elapsed_ms"], 6_250);
        assert_eq!(live_rendered["error"]["details"]["budget_ms"], 6_000);
        assert_eq!(
            live_rendered["error"]["details"]["sqlite_extended_code"],
            rusqlite::ffi::SQLITE_BUSY_RECOVERY
        );
    });
}

// Exhausting the shared operation deadline with SQLITE_PROTOCOL (15) during
// store open classifies as `StoreOpen` with native code 15 preserved on both
// writable (`work_evaluate_on`, `AgentVerbs::evaluate` target resolution) and
// read-only (`AgentVerbs::next` peek -> `read_store_at`) open boundaries; post-
// open storage preflight reads (`acceptance_evaluation.rs`) and measurement
// phases map expired `SQLITE_BUSY*` and `SQLITE_PROTOCOL` to their phase with
// native codes preserved; and non-expired protocol failures still retry cleanly.
#[test]
fn store_open_protocol_and_preflight_read_expiry_preserve_phase_and_codes() {
    let deadline = Duration::from_secs(6);
    let native_recovery = || {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy,
                extended_code: rusqlite::ffi::SQLITE_BUSY_RECOVERY,
            },
            Some("database is locked".into()),
        ))
    };
    let native_protocol = || {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PROTOCOL),
            Some("locking protocol".into()),
        ))
    };
    with_test_clock(|_| {
        let fixture = fixture("evaluate-shared-deadline-store-open-protocol");

        // 1. Writable store open hitting SQLITE_PROTOCOL after shared deadline
        // expiry maps to `StoreOpen` preserving native primary/extended code 15.
        let fresh_service = service(&fixture.database, &fixture.project);
        let scope = OperationDeadlineScope::lasting(deadline);
        advance_test_clock(deadline + Duration::from_millis(250));
        let injected = crate::storage::inject_locking_protocol(
            crate::storage::OpenPhase::ProbeSnapshot,
            usize::MAX,
        );
        let open_refusal = fresh_service
            .work_evaluate_on(&fixture.input, at(5))
            .expect_err("expired SQLITE_PROTOCOL during writable open must classify as StoreOpen");
        assert!(
            matches!(
                &open_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    ..
                }
            ),
            "{open_refusal:?}"
        );
        let rendered = crate::store_error_value(&open_refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "store_open");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 6_250);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
        assert_eq!(
            rendered["error"]["details"]["sqlite_primary_code"],
            rusqlite::ffi::SQLITE_PROTOCOL
        );
        assert_eq!(
            rendered["error"]["details"]["sqlite_extended_code"],
            rusqlite::ffi::SQLITE_PROTOCOL
        );

        // Preflight `ReadOnlyReplay` mapping never demotes an already-classified
        // `StoreOpen` refusal.
        let preserved = crate::storage::map_expired_phase_error(
            crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
            open_refusal,
        );
        assert!(
            matches!(
                &preserved,
                StoreError::WorkWriterAdmissionRefused {
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    ..
                }
            ),
            "{preserved:?}"
        );

        // 2. Verb-layer `AgentVerbs::evaluate` (`target_unfocused` ->
        // `inspect_work` writable cached-store open) hitting SQLITE_PROTOCOL
        // after expiry preserves `StoreOpen` with native code 15 through the
        // verb's outer `ReadOnlyReplay` mapping.
        let verbs = crate::verbs::AgentVerbs::new(
            fixture.database.clone(),
            fixture.project.clone(),
            "tester".into(),
            SessionId("session-a".into()),
            None,
        );
        let verb_input = crate::verbs::EvaluateInput {
            work_ref: fixture.input.work_ref.clone(),
            mode: fixture.input.mode.clone(),
            acceptance_basis: fixture.input.acceptance_basis,
            evidence_basis: fixture.input.evidence_basis,
            verdicts: fixture.input.verdicts.clone(),
            attempt: fixture.input.attempt.clone(),
            source_id: fixture.input.source_id.clone(),
            model: fixture.input.model.clone(),
            execution_identity: fixture.input.execution_identity.clone(),
            parent_session: fixture.input.parent_session.clone(),
            supersedes: fixture.input.supersedes.clone(),
        };
        let verb_err = verbs
            .evaluate(verb_input, at(5))
            .expect_err("expired writable open SQLITE_PROTOCOL must stay StoreOpen through verb");
        assert!(
            matches!(
                &verb_err.error,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    ..
                }
            ),
            "{:?}",
            verb_err.error
        );

        // 3. Separate read-only opener (`AgentVerbs::next` peek -> `read_store_at`
        // -> `SqliteStore::open_existing_read_only`) hitting SQLITE_PROTOCOL
        // after expiry also maps to `StoreOpen` preserving native code 15.
        let peek_err = verbs
            .next(
                &crate::verbs::NextInput {
                    peek: true,
                    ..Default::default()
                },
                at(5),
            )
            .expect_err("expired read-only open SQLITE_PROTOCOL must classify as StoreOpen");
        assert!(
            matches!(
                &peek_err.error,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    ..
                }
            ),
            "{:?}",
            peek_err.error
        );

        // `SourceRead` boundary also maps expired `SQLITE_PROTOCOL` preserving
        // code 15 and `before_writer_admission` certainty.
        let source_protocol = crate::storage::map_expired_phase_error(
            crate::storage::WorkWriterAdmissionPhase::SourceRead,
            native_protocol(),
        );
        let source_rendered = crate::store_error_value(&source_protocol);
        assert_eq!(source_rendered["error"]["details"]["phase"], "source_read");
        assert_eq!(
            source_rendered["error"]["details"]["certainty"],
            "before_writer_admission"
        );
        assert_eq!(
            source_rendered["error"]["details"]["sqlite_primary_code"],
            rusqlite::ffi::SQLITE_PROTOCOL
        );
        assert_eq!(
            source_rendered["error"]["details"]["sqlite_extended_code"],
            rusqlite::ffi::SQLITE_PROTOCOL
        );
        drop(injected);
        drop(scope);

        // 4. Post-open storage preflight boundary (`acceptance_evaluation.rs`
        // item/run load): passes raw SQLite error through before expiry, and
        // classifies both expired `SQLITE_BUSY_RECOVERY` (261) and expired
        // `SQLITE_PROTOCOL` (15) as `ReadOnlyReplay` preserving native codes
        // and shared-window timing.
        let opened_service = service(&fixture.database, &fixture.project);
        let preflight_pre_expiry = crate::storage::with_preflight_read_error_hook(
            move || Some(native_recovery()),
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                opened_service
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err("pre-expiry storage preflight busy passes raw SQLite error")
            },
        );
        assert!(
            matches!(
                &preflight_pre_expiry,
                StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                    if error.extended_code == rusqlite::ffi::SQLITE_BUSY_RECOVERY
            ),
            "{preflight_pre_expiry:?}"
        );

        let preflight_busy_expired = crate::storage::with_preflight_read_error_hook(
            move || {
                advance_test_clock(deadline + Duration::from_millis(250));
                Some(native_recovery())
            },
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                opened_service
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err("expired storage preflight busy must classify as ReadOnlyReplay")
            },
        );
        assert!(
            matches!(
                &preflight_busy_expired,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY_RECOVERY),
                    ..
                }
            ),
            "{preflight_busy_expired:?}"
        );

        let preflight_protocol_expired = crate::storage::with_preflight_read_error_hook(
            move || {
                advance_test_clock(deadline + Duration::from_millis(250));
                Some(native_protocol())
            },
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                opened_service
                    .work_evaluate_on(&fixture.input, at(5))
                    .expect_err(
                        "expired storage preflight SQLITE_PROTOCOL must classify as ReadOnlyReplay",
                    )
            },
        );
        assert!(
            matches!(
                &preflight_protocol_expired,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                    ..
                }
            ),
            "{preflight_protocol_expired:?}"
        );

        // 5. Before expiry, a transient single SQLITE_PROTOCOL hit during open
        // still retries cleanly inside the shared deadline and commits.
        let retrying_service = service(&fixture.database, &fixture.project);
        let _retry_scope = OperationDeadlineScope::lasting(deadline);
        let _single_protocol =
            crate::storage::inject_locking_protocol(crate::storage::OpenPhase::ProbeSnapshot, 1);
        let committed = retrying_service
            .work_evaluate_on(&fixture.input, at(6))
            .expect("transient pre-expiry SQLITE_PROTOCOL must retry and commit");
        assert!(!committed.replayed);
    });
}

// BEGIN IMMEDIATE native SQLITE_PROTOCOL (15): pre-expiry preserves raw SQLite
// failure; expired classifies as `BeginImmediate` with native codes 15/15 and
// `acquisition_not_started` certainty; non-autocommit preserves `NotAutocommit`.
#[test]
fn begin_immediate_protocol_expiry_preserves_phase_and_codes() {
    let deadline = Duration::from_secs(6);
    let raw_protocol = || {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PROTOCOL),
            Some("locking protocol".into()),
        )
    };
    let pre_expiry_begin = crate::storage::classify_begin_immediate_error(
        raw_protocol(),
        true,
        false,
        Duration::from_millis(500),
        deadline,
    );
    assert!(
        matches!(
            &pre_expiry_begin,
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == rusqlite::ffi::SQLITE_PROTOCOL
        ),
        "{pre_expiry_begin:?}"
    );

    let expired_begin = crate::storage::classify_begin_immediate_error(
        raw_protocol(),
        true,
        true,
        deadline + Duration::from_millis(250),
        deadline,
    );
    assert!(
        matches!(
            &expired_begin,
            StoreError::WorkWriterAdmissionRefused {
                reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
                elapsed_ms: 6_250,
                budget_ms: 6_000,
                sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                ..
            }
        ),
        "{expired_begin:?}"
    );
    let begin_rendered = crate::store_error_value(&expired_begin);
    assert_eq!(
        begin_rendered["error"]["details"]["phase"],
        "begin_immediate"
    );
    assert_eq!(
        begin_rendered["error"]["details"]["certainty"],
        "acquisition_not_started"
    );
    assert_eq!(
        begin_rendered["error"]["details"]["sqlite_primary_code"],
        rusqlite::ffi::SQLITE_PROTOCOL
    );
    assert_eq!(
        begin_rendered["error"]["details"]["sqlite_extended_code"],
        rusqlite::ffi::SQLITE_PROTOCOL
    );

    let non_autocommit_begin = crate::storage::classify_begin_immediate_error(
        raw_protocol(),
        false,
        true,
        deadline + Duration::from_millis(250),
        deadline,
    );
    assert!(
        matches!(
            &non_autocommit_begin,
            StoreError::WorkWriterAdmissionRefused {
                reason: crate::storage::WorkWriterAdmissionReason::NotAutocommit,
                phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
                ..
            }
        ),
        "{non_autocommit_begin:?}"
    );
}

// When a replay fallback snapshot returns a miss (or still-owed result) only
// after the shared operation deadline has expired, the caller receives the
// shared-window `ReadOnlyReplay` expiry rather than the earlier, shorter
// `BeginImmediate` refusal.
#[test]
fn fallback_miss_after_deadline_expiry_returns_read_only_replay_instead_of_stale_begin() {
    let deadline = Duration::from_secs(6);
    let short_lock_wait = Duration::from_millis(500);
    with_test_clock(|_| {
        let fixture = fixture("evaluate-shared-deadline-fallback-miss-expiry");
        let seed_eval = service(&fixture.database, &fixture.project);
        let first = seed_eval
            .work_evaluate_on(&fixture.input, at(4))
            .expect("initial evaluation commits");
        assert!(!first.replayed);
        // Move the holder's focus onto a second item so `focus_owed == true`
        // and the fallback snapshot stays a miss (still owed -> Ok(None)).
        let other = proposed_root(
            seed_eval
                .work_propose(
                    root_input("other focused item", "fallback-miss-other-add"),
                    at(5),
                )
                .expect("add other item"),
        );
        seed_eval
            .work_update_on(
                Some(&other.short_ref),
                WorkUpdateInput::Claim {
                    ttl_seconds: Some(3_600),
                    recovery_reason: None,
                    idempotency_key: "fallback-miss-other-claim".into(),
                },
                at(6),
            )
            .expect("claim other item to move holder focus");

        let evaluator = service(&fixture.database, &fixture.project);
        let contender = Contender::connect(&fixture.database);
        contender.take();
        // Probes 1 (`early`) and 2 (`fresh`) run before writer admission;
        // BEGIN IMMEDIATE fails busy at 500 ms (before the 6 s deadline);
        // probe 3 is the fallback snapshot, during which the clock crosses the
        // 6 s shared deadline while the obligation is still owed (miss).
        let mut probe_calls = 0usize;
        let refusal = crate::storage::with_store_lock_wait(short_lock_wait, || {
            crate::storage::with_replay_probe_error_hook(
                move || {
                    probe_calls += 1;
                    if probe_calls == 3 {
                        advance_test_clock(
                            deadline.saturating_sub(short_lock_wait) + Duration::from_millis(250),
                        );
                    }
                    None
                },
                || {
                    let _deadline = OperationDeadlineScope::lasting(deadline);
                    evaluator
                        .work_evaluate_on(&fixture.input, at(7))
                        .expect_err(
                            "fallback miss crossing shared deadline must return ReadOnlyReplay",
                        )
                },
            )
        });
        contender.release_and_join();
        assert!(
            matches!(
                &refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{refusal:?}"
        );
        let rendered = crate::store_error_value(&refusal);
        assert_eq!(rendered["error"]["details"]["phase"], "read_only_replay");
        assert_eq!(
            rendered["error"]["details"]["certainty"],
            "read_only_no_write"
        );
        assert_eq!(rendered["error"]["details"]["elapsed_ms"], 6_250);
        assert_eq!(rendered["error"]["details"]["budget_ms"], 6_000);
    });
}

// When an early replay probe crosses the shared operation deadline and returns
// either `Miss` (even with a stale acceptance basis that would otherwise
// produce a business conflict) or `Owed` (requiring focus/registration), expiry
// settles immediately as `ReadOnlyReplay` without entering acceptance preflight
// or writer admission.
#[test]
fn replay_probe_expiry_settles_on_miss_and_owed_outcomes() {
    let deadline = Duration::from_secs(6);
    with_test_clock(|_| {
        let fixture = fixture("evaluate-shared-deadline-probe-miss-and-owed-expiry");
        let evaluator = service(&fixture.database, &fixture.project);

        // Case 1: Expired `Miss` on a stale acceptance basis must settle as
        // `ReadOnlyReplay` instead of proceeding to `AcceptanceBasisConflict`.
        let mut stale_input = fixture.input.clone();
        stale_input.acceptance_basis = fixture.input.acceptance_basis + 1;
        let miss_refusal = crate::storage::with_replay_probe_error_hook(
            move || {
                advance_test_clock(deadline + Duration::from_millis(250));
                None
            },
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                evaluator
                    .work_evaluate_on(&stale_input, at(5))
                    .expect_err("expired probe miss must settle as ReadOnlyReplay")
            },
        );
        assert!(
            matches!(
                &miss_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{miss_refusal:?}"
        );

        // Case 2: Seed the evaluation, move holder focus elsewhere so a resend
        // hits `Owed`, then cross the shared deadline during the `early` probe
        // -> settles as `ReadOnlyReplay` before `fresh` / writer admission.
        let committed = evaluator
            .work_evaluate_on(&fixture.input, at(5))
            .expect("seed evaluation");
        assert!(!committed.replayed);
        let other = proposed_root(
            evaluator
                .work_propose(
                    root_input("other item for owed probe", "probe-owed-other-add"),
                    at(6),
                )
                .expect("add other item"),
        );
        evaluator
            .work_update_on(
                Some(&other.short_ref),
                WorkUpdateInput::Claim {
                    ttl_seconds: Some(3_600),
                    recovery_reason: None,
                    idempotency_key: "probe-owed-other-claim".into(),
                },
                at(7),
            )
            .expect("claim other item to make focus owed");

        let probe_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe_calls_hook = std::sync::Arc::clone(&probe_calls);
        let owed_refusal = crate::storage::with_replay_probe_error_hook(
            move || {
                probe_calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                advance_test_clock(deadline + Duration::from_millis(250));
                None
            },
            || {
                let _scope = OperationDeadlineScope::lasting(deadline);
                evaluator
                    .work_evaluate_on(&fixture.input, at(8))
                    .expect_err("expired probe owed must settle as ReadOnlyReplay")
            },
        );
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            matches!(
                &owed_refusal,
                StoreError::WorkWriterAdmissionRefused {
                    reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
                    phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    elapsed_ms: 6_250,
                    budget_ms: 6_000,
                    ..
                }
            ),
            "{owed_refusal:?}"
        );
    });
}

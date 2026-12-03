//! One operation's absolute deadline, shared by every wait it makes.
//!
//! An operation that opens the store and then writes to it would otherwise
//! give each wait its own full timeout: the store's open lock, each
//! statement's busy timeout, the open's retries, a Git read and the writer's
//! `BEGIN IMMEDIATE`. Under concurrent writers those waits add up to several
//! minutes. Inside this scope they all end at one instant, taken when the
//! operation began: the operation limit, at least
//! [`crate::operation_time::MINIMUM`]. Crossing it ends the waiting step with
//! its ordinary busy refusal — before any write transaction begins, or by
//! rolling back an admitted write transaction before `COMMIT` if the deadline
//! expires while preparing the commit; nothing is retried and no limit is
//! raised.
//!
//! No write begins after the deadline, even with the writer free, since the
//! operation's answer is due by then; a read that needs no wait still runs.
//! An operation that writes leaves nothing to write once its write commits,
//! so no wait can stand between a recorded result and its answer.
//!
//! The deadline bounds every wait Engram controls: the store's open lock,
//! SQLite's busy handler across open, read snapshots and writer admission, the
//! open's journal-switch and protocol-retry loops, the wait for a service's
//! shared connection, source reads, and writer admission/commit. SQLite's
//! internal WAL-index recovery retry (`walTryBeginRead`) sleeps without
//! invoking the busy handler if entered before expiry.

use std::cell::Cell;
#[cfg(test)]
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
struct DeadlineWindow {
    started: Instant,
    deadline: Instant,
}

thread_local! {
    static DEADLINE: Cell<Option<DeadlineWindow>> = const { Cell::new(None) };
}

#[cfg(test)]
type WaitPauseHook = Box<dyn FnMut(Instant)>;

#[cfg(test)]
thread_local! {
    static DISABLED: Cell<bool> = const { Cell::new(false) };
    static TEST_CLOCK: Cell<Option<Instant>> = const { Cell::new(None) };
    static WAIT_PAUSE_HOOK: RefCell<Option<WaitPauseHook>> = const { RefCell::new(None) };
}

/// Current monotonic instant. Under `with_test_clock` in unit tests this
/// reads the deterministic thread-local test clock instead of wall time.
pub(crate) fn now() -> Instant {
    #[cfg(test)]
    if let Some(instant) = TEST_CLOCK.with(Cell::get) {
        return instant;
    }
    Instant::now()
}

/// Sleeps for `pause` on the real clock, or advances the active test clock by
/// `pause` without wall-clock sleeping.
pub(crate) fn wait_pause(pause: Duration) {
    #[cfg(test)]
    if let Some(advanced) = TEST_CLOCK.with(|slot| {
        let current = slot.get()?;
        let next = current + pause;
        slot.set(Some(next));
        Some(next)
    }) {
        WAIT_PAUSE_HOOK.with(|slot| {
            let hook = slot.borrow_mut().take();
            if let Some(mut hook) = hook {
                hook(advanced);
                if slot.borrow().is_none() {
                    *slot.borrow_mut() = Some(hook);
                }
            }
        });
        std::thread::yield_now();
        return;
    }
    std::thread::sleep(pause);
}

#[cfg(test)]
pub(crate) fn test_clock_active() -> bool {
    TEST_CLOCK.with(|slot| slot.get().is_some())
}

#[cfg(test)]
pub(crate) fn with_test_clock<T>(act: impl FnOnce(Instant) -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_CLOCK.with(|slot| slot.set(self.0));
        }
    }
    let start = Instant::now();
    let _restore = Restore(TEST_CLOCK.with(|slot| slot.replace(Some(start))));
    act(start)
}

#[cfg(test)]
pub(crate) fn advance_test_clock(delta: Duration) {
    TEST_CLOCK.with(|slot| {
        let current = slot
            .get()
            .expect("advance_test_clock requires with_test_clock");
        slot.set(Some(current + delta));
    });
}

#[cfg(test)]
pub(crate) fn with_wait_pause_hook<T>(
    hook: impl FnMut(Instant) + 'static,
    act: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Box<dyn FnMut(Instant)>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WAIT_PAUSE_HOOK.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(WAIT_PAUSE_HOOK.with(|slot| slot.borrow_mut().replace(Box::new(hook))));
    act()
}

/// Runs `act` with operations on this thread taking no deadline of their
/// own, so each wait has only its own ordinary limit, as every wait had
/// before operations shared one: the counterfactual a test compares with.
#[cfg(test)]
pub(crate) fn without_operation_deadlines<T>(act: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISABLED.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(DISABLED.with(|slot| slot.replace(true)));
    act()
}

/// While it lives, the waits this thread makes end at its deadline. A nested
/// scope keeps the earlier deadline, so an inner step never extends the
/// operation that contains it. Dropping it, by return or by unwinding, puts
/// back what the thread had before.
#[must_use = "the deadline ends when the scope is dropped"]
pub(crate) struct OperationDeadlineScope {
    previous: Option<DeadlineWindow>,
    _thread: PhantomData<Rc<()>>,
}

impl OperationDeadlineScope {
    /// The operation limit from now: [`crate::operation_time::MINIMUM`].
    pub(crate) fn operation() -> Self {
        #[cfg(test)]
        if DISABLED.with(Cell::get) {
            return Self::until(None);
        }
        Self::lasting(crate::operation_time::MINIMUM)
    }

    /// A deadline `budget` from now, for a test that bounds an operation's
    /// budget without waiting a minute.
    pub(crate) fn lasting(budget: Duration) -> Self {
        let started = now();
        Self::until(
            started
                .checked_add(budget)
                .map(|deadline| DeadlineWindow { started, deadline }),
        )
    }

    fn until(window: Option<DeadlineWindow>) -> Self {
        let previous = DEADLINE.with(Cell::get);
        let chosen = match (previous, window) {
            (Some(prev), Some(next)) if next.deadline < prev.deadline => Some(next),
            (Some(prev), _) => Some(prev),
            (None, next) => next,
        };
        DEADLINE.with(|slot| slot.set(chosen));
        Self {
            previous,
            _thread: PhantomData,
        }
    }
}

impl Drop for OperationDeadlineScope {
    fn drop(&mut self) {
        DEADLINE.with(|slot| slot.set(self.previous));
    }
}

fn current_window() -> Option<DeadlineWindow> {
    DEADLINE.try_with(Cell::get).ok().flatten()
}

/// When the current operation's waits end; `None` outside an operation.
pub(crate) fn current() -> Option<Instant> {
    current_window().map(|window| window.deadline)
}

/// Elapsed duration since the active operation deadline window began.
pub(crate) fn elapsed() -> Option<Duration> {
    elapsed_at(now())
}

/// Elapsed duration of the active operation deadline window at `instant`.
pub(crate) fn elapsed_at(instant: Instant) -> Option<Duration> {
    current_window().map(|window| instant.saturating_duration_since(window.started))
}

/// Total budget of the active operation deadline window.
pub(crate) fn budget() -> Option<Duration> {
    current_window().map(|window| window.deadline.saturating_duration_since(window.started))
}

/// Whether an active operation deadline has already been reached or passed.
pub(crate) fn is_expired() -> bool {
    current().is_some_and(|deadline| now() >= deadline)
}

/// How long a wait that begins now may last: at most `ordinary`, and never
/// past the current operation's deadline.
pub(crate) fn cap(ordinary: Duration) -> Duration {
    current().map_or(ordinary, |deadline| {
        ordinary.min(deadline.saturating_duration_since(now()))
    })
}

/// The earlier of two optional deadlines.
pub(crate) fn earliest(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nested_scope_never_extends_the_operation_and_drop_restores_it() {
        with_test_clock(|start| {
            assert_eq!(current(), None);
            let outer = OperationDeadlineScope::lasting(Duration::from_secs(5));
            let outer_deadline = current().expect("an operation deadline");
            assert_eq!(outer_deadline, start + Duration::from_secs(5));
            {
                let _inner = OperationDeadlineScope::lasting(Duration::from_secs(600));
                assert_eq!(current(), Some(outer_deadline));
            }
            {
                let _inner = OperationDeadlineScope::lasting(Duration::from_millis(1));
                assert_eq!(current(), Some(start + Duration::from_millis(1)));
                assert!(current().expect("an inner deadline") < outer_deadline);
            }
            assert_eq!(current(), Some(outer_deadline));
            advance_test_clock(Duration::from_secs(2));
            assert_eq!(cap(Duration::from_secs(60)), Duration::from_secs(3));
            assert_eq!(cap(Duration::from_millis(3)), Duration::from_millis(3));
            drop(outer);
            assert_eq!(current(), None);
            assert_eq!(cap(Duration::from_secs(60)), Duration::from_secs(60));
        });
    }
}

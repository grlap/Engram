//! How long an open's connection waits for a lock another connection holds.
//!
//! Ordinary opens give SQLite a busy timeout. SQLite counts that timeout as
//! the sum of the sleeps it asks for, not as the time that passes, and a
//! sleep can last longer than asked, so a wait can overrun its timeout. A
//! copy for a backup has a deadline to keep, so its connections wait through
//! a busy handler that reads the clock instead: each wait ends at the copy's
//! deadline, and at most [`LOCK_WAIT`] after it began.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// The longest one lock wait lasts, for an ordinary open's busy timeout and
/// on a copy's connection: the shared minimum operation timeout.
pub(super) const LOCK_WAIT: Duration = crate::operation_time::MINIMUM;

#[cfg(test)]
thread_local! {
    static STORE_LOCK_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// How long an ordinary open's connection waits for a lock: [`LOCK_WAIT`].
pub(super) fn store_lock_wait() -> Duration {
    #[cfg(test)]
    if let Some(wait) = STORE_LOCK_WAIT.with(Cell::get) {
        return wait;
    }
    crate::operation_time::test_aware_lock_wait()
}

/// Runs `act` with the stores opened on this thread waiting `wait` for a
/// lock, for a test that waits a store's whole busy timeout out on the real
/// clock without waiting a minute.
#[cfg(test)]
pub(crate) fn with_store_lock_wait<T>(wait: Duration, act: impl FnOnce() -> T) -> T {
    struct Restore(Option<Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STORE_LOCK_WAIT.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(STORE_LOCK_WAIT.with(|slot| slot.replace(Some(wait))));
    act()
}

/// The longest a copy's connection sleeps between two tries for a lock.
const POLL: Duration = Duration::from_millis(2);

/// The pause between two tries to switch an ordinary open's journal mode.
const JOURNAL_RETRY_PAUSE: Duration = Duration::from_millis(5);

/// How an open's connection waits for a lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LockWait {
    /// SQLite's own busy timeout, for ordinary opens.
    Timeout(Duration),
    /// The clock-read busy handler of a copy, or of an open inside a control
    /// allowance, bounded by the deadline of the [`CopyWaitScope`] the
    /// connection is used in.
    CopyDeadline,
}

impl LockWait {
    /// Installs the wait on `connection`, replacing any busy handler or
    /// timeout it had.
    pub(super) fn install(self, connection: &rusqlite::Connection) -> rusqlite::Result<()> {
        match self {
            Self::Timeout(timeout) => connection.busy_timeout(timeout),
            Self::CopyDeadline => connection.busy_handler(Some(copy_busy)),
        }
    }

    /// When a retry that SQLite does not send through the busy handler must
    /// stop, for a retry loop that begins `now`. A copy without a scope has
    /// no limit, and so no retry.
    pub(super) fn retry_limit(self, now: Instant) -> Option<Instant> {
        match self {
            Self::Timeout(timeout) => Some(now + timeout),
            Self::CopyDeadline => current().and_then(|wait| limit(now, wait.deadline)),
        }
    }

    /// The pause before the next such retry at `now`, or `None` once `limit`
    /// is reached. A copy's pause never sleeps past its limit.
    pub(super) fn retry_pause(self, limit: Option<Instant>, now: Instant) -> Option<Duration> {
        let limit = limit?;
        match self {
            Self::Timeout(_) => (now < limit).then_some(JOURNAL_RETRY_PAUSE),
            Self::CopyDeadline => {
                let left = limit.saturating_duration_since(now);
                (!left.is_zero()).then(|| left.min(JOURNAL_RETRY_PAUSE))
            }
        }
    }
}

/// The copy whose connections this thread is using: its deadline, and when
/// the current lock wait began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CopyWait {
    /// `None` when the deadline lies beyond what the clock can represent.
    deadline: Option<Instant>,
    episode_start: Instant,
}

const CONNECTION_SLOTS: usize = 16;

fn copy_busy_slot<const SLOT: usize>(count: i32) -> bool {
    copy_busy_for_slot(SLOT, count)
}

const SLOT_HANDLERS: [fn(i32) -> bool; CONNECTION_SLOTS] = [
    copy_busy_slot::<0>,
    copy_busy_slot::<1>,
    copy_busy_slot::<2>,
    copy_busy_slot::<3>,
    copy_busy_slot::<4>,
    copy_busy_slot::<5>,
    copy_busy_slot::<6>,
    copy_busy_slot::<7>,
    copy_busy_slot::<8>,
    copy_busy_slot::<9>,
    copy_busy_slot::<10>,
    copy_busy_slot::<11>,
    copy_busy_slot::<12>,
    copy_busy_slot::<13>,
    copy_busy_slot::<14>,
    copy_busy_slot::<15>,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActiveScope {
    token: u64,
    wait: CopyWait,
    /// Process-local connection identity whose ordinary busy timeout is saved
    /// while a scoped deadline handler replaces it.
    connection_id: Option<u64>,
    /// Dedicated busy-handler callback slot bound to `connection_id` while
    /// active on this thread so interleaved connections never read or update
    /// another connection's deadline or episode state.
    slot: Option<usize>,
    ordinary_timeout: Option<Duration>,
}

thread_local! {
    static NEXT_SCOPE_TOKEN: Cell<u64> = const { Cell::new(1) };
    /// Active clock-read wait scopes on this thread, keyed by unique token so
    /// nested, interleaved, and out-of-order drops remove only their own scope
    /// without clobbering or resurrecting another live scope.
    static ACTIVE_SCOPES: RefCell<Vec<ActiveScope>> = const { RefCell::new(Vec::new()) };
}

fn next_scope_token() -> u64 {
    NEXT_SCOPE_TOKEN
        .try_with(|cell| {
            let token = cell.get();
            cell.set(token.wrapping_add(1));
            token
        })
        .unwrap_or(0)
}

fn slot_for_connection(stack: &[ActiveScope], connection_id: u64) -> Option<usize> {
    if let Some(existing) = stack
        .iter()
        .rev()
        .find(|entry| entry.connection_id == Some(connection_id))
        .and_then(|entry| entry.slot)
    {
        return Some(existing);
    }
    (0..CONNECTION_SLOTS).find(|candidate| stack.iter().all(|entry| entry.slot != Some(*candidate)))
}

fn current_for_slot(slot: Option<usize>) -> Option<CopyWait> {
    ACTIVE_SCOPES
        .try_with(|stack| {
            let stack = stack.borrow();
            match slot {
                Some(slot) => stack
                    .iter()
                    .rev()
                    .find(|entry| entry.slot == Some(slot))
                    .map(|entry| entry.wait),
                None => stack
                    .iter()
                    .rev()
                    .find(|entry| entry.slot.is_none())
                    .map(|entry| entry.wait),
            }
        })
        .ok()
        .flatten()
}

fn current() -> Option<CopyWait> {
    current_for_slot(None)
}

fn set_episode_start_for_slot(slot: Option<usize>, now: Instant) {
    let _ = ACTIVE_SCOPES.try_with(|stack| {
        let mut stack = stack.borrow_mut();
        let entry = match slot {
            Some(slot) => stack
                .iter_mut()
                .rev()
                .find(|entry| entry.slot == Some(slot)),
            None => stack.iter_mut().rev().find(|entry| entry.slot.is_none()),
        };
        if let Some(entry) = entry {
            entry.wait.episode_start = now;
        }
    });
}

#[cfg(test)]
fn replace(wait: Option<CopyWait>) -> Option<CopyWait> {
    ACTIVE_SCOPES
        .try_with(|stack| {
            let mut stack = stack.borrow_mut();
            let previous = stack.last().map(|entry| entry.wait);
            match wait {
                Some(wait) => {
                    if let Some(entry) = stack.last_mut() {
                        entry.wait = wait;
                    } else {
                        stack.push(ActiveScope {
                            token: next_scope_token(),
                            wait,
                            connection_id: None,
                            slot: None,
                            ordinary_timeout: None,
                        });
                    }
                }
                None => {
                    stack.pop();
                }
            }
            previous
        })
        .ok()
        .flatten()
}

/// While it lives, the copy connections this thread uses wait for a lock
/// until `deadline`. Dropping it, by return or by unwinding, removes only its
/// own scope so nested or out-of-order scopes remain intact. Declare it before
/// the connections it covers, so that it outlives them: a copy connection used
/// without a scope waits for no lock at all.
#[must_use = "a copy connection waits for no lock once its scope is dropped"]
pub(in crate::storage) struct CopyWaitScope {
    token: u64,
}

impl CopyWaitScope {
    pub(super) fn enter(deadline: Option<Instant>) -> Self {
        let token = next_scope_token();
        let _ = ACTIVE_SCOPES.try_with(|stack| {
            stack.borrow_mut().push(ActiveScope {
                token,
                wait: CopyWait {
                    deadline,
                    episode_start: crate::storage::operation_deadline::now(),
                },
                connection_id: None,
                slot: None,
                ordinary_timeout: None,
            });
        });
        Self { token }
    }

    pub(super) fn enter_saving_timeout(
        connection_id: u64,
        deadline: Option<Instant>,
        ordinary: Duration,
    ) -> rusqlite::Result<(Self, usize)> {
        let token = next_scope_token();
        let slot = ACTIVE_SCOPES
            .try_with(|stack| {
                let mut stack = stack.borrow_mut();
                let slot = slot_for_connection(&stack, connection_id)?;
                stack.push(ActiveScope {
                    token,
                    wait: CopyWait {
                        deadline,
                        episode_start: crate::storage::operation_deadline::now(),
                    },
                    connection_id: Some(connection_id),
                    slot: Some(slot),
                    ordinary_timeout: Some(ordinary),
                });
                Some(slot)
            })
            .ok()
            .flatten()
            .ok_or_else(|| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("too many concurrent scoped connection waits on one thread".into()),
                )
            })?;
        Ok((Self { token }, slot))
    }
}

impl Drop for CopyWaitScope {
    fn drop(&mut self) {
        let _ = ACTIVE_SCOPES.try_with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(position) = stack.iter().rposition(|entry| entry.token == self.token) {
                stack.remove(position);
            }
        });
    }
}

/// Makes `connection` wait for a lock until `deadline` by the clock, while
/// the returned scope lives: SQLite's busy timeout counts the sleeps it asks
/// for, which can overrun, so a wait that must end at an operation's
/// deadline reads the clock instead. The caller puts the connection's own
/// busy timeout back before dropping the scope.
pub(in crate::storage) fn wait_until(
    connection: &rusqlite::Connection,
    deadline: Instant,
) -> rusqlite::Result<CopyWaitScope> {
    let scope = CopyWaitScope::enter(Some(deadline));
    LockWait::CopyDeadline.install(connection)?;
    Ok(scope)
}

pub(in crate::storage) fn wait_until_saving_timeout(
    connection: &rusqlite::Connection,
    connection_id: u64,
    deadline: Instant,
    ordinary: Duration,
) -> rusqlite::Result<CopyWaitScope> {
    let (scope, slot) =
        CopyWaitScope::enter_saving_timeout(connection_id, Some(deadline), ordinary)?;
    install_handler_for_slot(connection, slot)?;
    Ok(scope)
}

fn install_handler_for_slot(
    connection: &rusqlite::Connection,
    slot: usize,
) -> rusqlite::Result<()> {
    let handler = SLOT_HANDLERS.get(slot).copied().ok_or_else(|| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("invalid connection busy-handler slot".into()),
        )
    })?;
    connection.busy_handler(Some(handler))
}

/// The ordinary busy timeout saved by an enclosing scoped deadline wait for
/// `connection_id`, if any.
pub(in crate::storage) fn saved_ordinary_timeout_for(connection_id: u64) -> Option<Duration> {
    ACTIVE_SCOPES
        .try_with(|stack| {
            stack
                .borrow()
                .iter()
                .rev()
                .find(|entry| entry.connection_id == Some(connection_id))
                .and_then(|entry| entry.ordinary_timeout)
        })
        .ok()
        .flatten()
}

/// Reinstalls the clock-read busy handler bound to `connection_id` on
/// `connection` while an enclosing [`CopyWaitScope`] covers it.
pub(in crate::storage) fn install_copy_deadline_for(
    connection: &rusqlite::Connection,
    connection_id: u64,
) -> rusqlite::Result<()> {
    let slot = ACTIVE_SCOPES
        .try_with(|stack| {
            stack
                .borrow()
                .iter()
                .rev()
                .find(|entry| entry.connection_id == Some(connection_id))
                .and_then(|entry| entry.slot)
        })
        .ok()
        .flatten()
        .ok_or_else(|| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("no active connection busy-handler slot to restore".into()),
            )
        })?;
    install_handler_for_slot(connection, slot)
}

/// What a copy's busy handler does next.
#[derive(Debug, Eq, PartialEq)]
enum Decision {
    /// Sleep this long, then try the lock again.
    Wait(Duration),
    /// Give up the wait; SQLite reports the store busy.
    Refuse,
}

/// When a lock wait that began at `episode_start` ends: at the copy's
/// deadline, and at most [`LOCK_WAIT`] after it began.
fn limit(episode_start: Instant, deadline: Option<Instant>) -> Option<Instant> {
    let cap = episode_start.checked_add(LOCK_WAIT);
    match (cap, deadline) {
        (Some(cap), Some(deadline)) => Some(cap.min(deadline)),
        (cap, deadline) => cap.or(deadline),
    }
}

fn decide(now: Instant, episode_start: Instant, deadline: Option<Instant>) -> Decision {
    let Some(end) = limit(episode_start, deadline) else {
        return Decision::Refuse;
    };
    let left = end.saturating_duration_since(now);
    if left.is_zero() {
        Decision::Refuse
    } else {
        Decision::Wait(left.min(POLL))
    }
}

/// The busy handler of a copy's connections. SQLite passes how often it has
/// called it since that count last restarted, which happens for each
/// statement step rather than for each lock; a count of 0 starts a new wait.
/// A count that was not restarted can only shorten a wait, never lengthen
/// it. It reads the clock again after sleeping, so it never asks SQLite to try
/// the lock once the wait has ended. Without a scope it refuses at once.
fn copy_busy(count: i32) -> bool {
    copy_busy_in_slot(None, count)
}

fn copy_busy_for_slot(slot: usize, count: i32) -> bool {
    copy_busy_in_slot(Some(slot), count)
}

fn copy_busy_in_slot(slot: Option<usize>, count: i32) -> bool {
    let now = crate::storage::operation_deadline::now();
    #[cfg(test)]
    super::super::copy_trace::busy_enter(count, now);
    let Some(mut wait) = current_for_slot(slot) else {
        #[cfg(test)]
        super::super::copy_trace::busy_return(
            crate::storage::operation_deadline::now(),
            Some("no copy scope"),
        );
        return false;
    };
    if count == 0 {
        wait.episode_start = now;
        set_episode_start_for_slot(slot, now);
    }
    let retry = match decide(now, wait.episode_start, wait.deadline) {
        Decision::Refuse => false,
        Decision::Wait(pause) => {
            #[cfg(test)]
            let sleep_began = crate::storage::operation_deadline::now();
            crate::storage::operation_deadline::wait_pause(pause);
            let after = crate::storage::operation_deadline::now();
            #[cfg(test)]
            super::super::copy_trace::busy_sleep(after.saturating_duration_since(sleep_began));
            decide(after, wait.episode_start, wait.deadline) != Decision::Refuse
        }
    };
    #[cfg(test)]
    let finished = crate::storage::operation_deadline::now();
    #[cfg(test)]
    super::super::copy_trace::busy_return(
        finished,
        (!retry).then_some(if wait.deadline.is_some_and(|end| finished >= end) {
            "copy deadline"
        } else {
            "lock wait limit"
        }),
    );
    retry
}

/// Number of live clock-read wait scopes on this thread.
#[cfg(test)]
pub(crate) fn copy_scope_depth() -> usize {
    ACTIVE_SCOPES
        .try_with(|stack| stack.borrow().len())
        .unwrap_or(0)
}

/// Whether this thread is inside any clock-read wait scope.
#[cfg(test)]
pub(super) fn in_copy_scope() -> bool {
    current().is_some()
}

/// Whether this thread has an active operation-deadline wait scope covering
/// `connection_id`.
pub(in crate::storage) fn in_copy_scope_for(connection_id: u64) -> bool {
    ACTIVE_SCOPES
        .try_with(|stack| {
            stack
                .borrow()
                .iter()
                .any(|entry| entry.connection_id == Some(connection_id))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests;

//! Shared bounded local Git execution; callers supply fixed argument vectors.

use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 1024 * 1024;

// A resolution commit can name every task in the folder in completion (content
// and/or refusal, which are disjoint) and acceptance choice trailers. Allow a
// space and one hyphenated UUID per task for each trailer plus header headroom
// in addition to the usual header and message budget.
// Snapshot admission and choice verification both use cat-file commit. Leave
// other queries and stderr at their existing limits.
const MAX_COMMIT_BYTES: u64 = MAX_BYTES + 512 + 2 * 37 * super::super::directory::MAX_TASKS as u64;

/// The output limit of a listing that names folder paths: two records for
/// each of the 100,000 tasks a folder may hold, such as a diff's old and new
/// side or a status that lists a deleted file beside an untracked one, of at
/// most 512 bytes each, plus 1 MiB for everything else.
pub(crate) const MAX_LISTING_BYTES: u64 = 2 * 100_000 * 512 + 1024 * 1024;

#[cfg(all(test, windows))]
pub(crate) mod test_clock;

#[cfg(test)]
type QueryHook = Box<dyn Fn(&str)>;
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_QUERY: std::cell::RefCell<Option<QueryHook>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum StderrPolicy {
    ErrorOnly,
    RequireEmpty,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error("local Git admission query refused: {command} (exit {code:?})")]
    Nonzero { command: String, code: Option<i32> },
    #[error("Git admission output exceeded byte bound")]
    OutputLimit,
    #[error("local Git query exceeded its deadline")]
    Deadline,
    #[error("local Git query {command} reported unreadable input: {message}")]
    Stderr { command: String, message: String },
}

fn query_name<'a>(mut args: &[&'a str]) -> Result<&'a str> {
    while args.first() == Some(&"-c") {
        args = args
            .get(2..)
            .context("missing Git configuration override value")?;
    }
    args.first()
        .copied()
        .context("missing local Git query command")
}

pub(crate) fn run(
    root: &Path,
    args: &[&str],
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_observed(root, args, missing, input, bound)
}

// A multi-query read holds its own warning for the entire operation. Its
// component queries keep the same process bounds without new warning attempts.
pub(crate) fn run_observed(
    root: &Path,
    args: &[&str],
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
) -> Result<Vec<u8>> {
    ensure!(
        !bound.is_zero() && bound <= crate::source::MAX_BUDGET,
        "invalid local Git query deadline"
    );
    ensure!(
        input.is_none_or(|bytes| bytes.len() as u64 <= MAX_BYTES),
        "Git admission input exceeded byte bound"
    );
    let command_name = query_name(args)?;
    #[cfg(test)]
    if matches!(args, ["cat-file", _, _]) {
        super::super::folder_counts::git_object_metadata(1);
    }
    let mut command = super::command(root, args);
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    if args.first() == Some(&"check-ignore") {
        // check-ignore accepts pathname input, not pathspec magic. These inputs
        // are generated canonical project/task paths, never caller patterns.
        for name in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            command.env_remove(name);
        }
    }
    run_command_bounded(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        bound,
        StderrPolicy::ErrorOnly,
        match args {
            ["cat-file", "commit", _] => MAX_COMMIT_BYTES,
            _ => MAX_BYTES,
        },
    )
}

/// The NUL-terminated paths of `input` that an ignore rule effectively
/// excludes, as plain `check-ignore` reports them: a path a negated `!` rule
/// re-includes is not reported. Input and output take the folder listing
/// limit, so a whole folder's files are asked in one query.
pub(crate) fn ignored_paths(root: &Path, input: &[u8], bound: Duration) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    let mut command = super::command(root, &["check-ignore", "-z", "--stdin"]);
    command.env_remove("GIT_ATTR_SOURCE");
    // check-ignore accepts pathname input, not pathspec magic.
    for name in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    run_command_bounded(
        command,
        "check-ignore",
        true,
        Some((input, MAX_LISTING_BYTES)),
        bound,
        StderrPolicy::ErrorOnly,
        MAX_LISTING_BYTES,
    )
}

/// A path listing whose output grows with the number of paths it names, such
/// as a commit diff, under the caller's output limit instead of the general
/// one; every other bound and the hardened environment are the same.
pub(crate) fn run_listing_observed(
    root: &Path,
    args: &[&str],
    bound: Duration,
    output_limit: u64,
) -> Result<Vec<u8>> {
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    run_command_bounded(
        command,
        command_name,
        false,
        None,
        bound,
        StderrPolicy::ErrorOnly,
        output_limit,
    )
}

/// A full-history path listing (`GIT_SHALLOW_FILE=/dev/null`) fed via `--stdin`
/// under an absolute shared deadline so shallow boundaries cannot hide ancestry
/// and missing parent objects fail closed.
pub(crate) fn run_listing_full_history_until_with_input(
    root: &Path,
    args: &[&str],
    input: &[u8],
    deadline: Instant,
    output_limit: u64,
) -> Result<Vec<u8>> {
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env("GIT_SHALLOW_FILE", "/dev/null");
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        Some((input, MAX_LISTING_BYTES)),
        QueryDeadline::Absolute(deadline),
        StderrPolicy::ErrorOnly,
        move |stdout| {
            let mut bytes = Vec::new();
            stdout.take(output_limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > output_limit {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

/// Run a full-history local Git query (`GIT_SHALLOW_FILE=/dev/null`) under an
/// absolute deadline so shallow boundaries cannot hide ancestry; missing parent
/// objects fail closed.
pub(crate) fn run_full_history_until(
    root: &Path,
    args: &[&str],
    deadline: Instant,
) -> Result<Vec<u8>> {
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env("GIT_SHALLOW_FILE", "/dev/null");
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        None,
        QueryDeadline::Absolute(deadline),
        StderrPolicy::ErrorOnly,
        |stdout| {
            let mut bytes = Vec::new();
            stdout.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

/// Stream NUL-delimited commit records from a full-history local Git query
/// (`GIT_SHALLOW_FILE=/dev/null`) under an absolute deadline. Each record is
/// bounded by `MAX_COMMIT_BYTES + 512` bytes, while unrelated records are
/// discarded immediately without accumulating in memory.
pub(crate) fn stream_full_history_records_until<T, F>(
    root: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    deadline: Instant,
    mut on_record: F,
) -> Result<Vec<T>>
where
    T: Send + 'static,
    F: FnMut(&[u8]) -> Result<Option<T>> + Send + 'static,
{
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env("GIT_SHALLOW_FILE", "/dev/null");
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    let max_record = (MAX_COMMIT_BYTES + 512) as usize;
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        input.map(|bytes| (bytes, MAX_LISTING_BYTES)),
        QueryDeadline::Absolute(deadline),
        StderrPolicy::ErrorOnly,
        move |stdout| {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stdout);
            let mut record = Vec::new();
            let mut results = Vec::new();
            let mut saw_any = false;
            loop {
                record.clear();
                let n = (&mut reader)
                    .take((max_record + 1) as u64)
                    .read_until(0, &mut record)?;
                if n == 0 {
                    break;
                }
                saw_any = true;
                let had_nul = record.last() == Some(&0);
                if record.len() > max_record {
                    return Err(Failure::OutputLimit.into());
                }
                if had_nul {
                    record.pop();
                }
                if !record.is_empty()
                    && let Some(item) = on_record(&record)?
                {
                    results.push(item);
                }
            }
            Ok((results, !saw_any))
        },
    )
}

/// Stream newline-delimited lines from a full-history local Git query
/// (`GIT_SHALLOW_FILE=/dev/null`) fed via `--stdin` under an absolute deadline.
/// Unmatched lines are discarded immediately so large sibling histories never
/// accumulate in memory or hit `MAX_LISTING_BYTES`.
pub(crate) fn stream_full_history_lines_until_with_input<T, F>(
    root: &Path,
    args: &[&str],
    input: &[u8],
    deadline: Instant,
    mut on_line: F,
) -> Result<Vec<T>>
where
    T: Send + 'static,
    F: FnMut(&str) -> Result<Option<T>> + Send + 'static,
{
    let command_name = query_name(args)?;
    let mut command = super::command(root, args);
    command.env("GIT_SHALLOW_FILE", "/dev/null");
    command.env_remove("GIT_ATTR_SOURCE");
    command.env("GIT_LITERAL_PATHSPECS", "1");
    const MAX_LINE_BYTES: usize = 4096;
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        Some((input, MAX_LISTING_BYTES)),
        QueryDeadline::Absolute(deadline),
        StderrPolicy::ErrorOnly,
        move |stdout| {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = Vec::new();
            let mut results = Vec::new();
            let mut saw_any = false;
            loop {
                line.clear();
                let n = (&mut reader)
                    .take((MAX_LINE_BYTES + 1) as u64)
                    .read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                saw_any = true;
                if line.len() > MAX_LINE_BYTES {
                    return Err(Failure::OutputLimit.into());
                }
                let text = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
                if !text.is_empty()
                    && let Some(item) = on_line(text)?
                {
                    results.push(item);
                }
            }
            Ok((results, !saw_any))
        },
    )
}

#[derive(Clone, Copy)]
enum QueryDeadline {
    Relative(Duration),
    Absolute(Instant),
    #[cfg(any(test, debug_assertions))]
    Unbounded,
}

/// Run an already isolated local query with the same output and time bounds.
/// The caller owns its Git configuration and fixed argument vector.
pub(crate) fn run_command(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<&[u8]>,
    bound: Duration,
    stderr_policy: StderrPolicy,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_command_bounded(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        bound,
        stderr_policy,
        MAX_BYTES,
    )
}

/// Runs `command` bounded by the caller's exact absolute `deadline` without
/// re-anchoring a remaining duration against a later clock read.
pub(crate) fn run_command_until(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<&[u8]>,
    deadline: Instant,
    stderr_policy: StderrPolicy,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_command_read_stdout_at(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        QueryDeadline::Absolute(deadline),
        stderr_policy,
        move |stdout| {
            let mut bytes = Vec::new();
            stdout.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

#[cfg(any(test, debug_assertions))]
pub(crate) fn run_command_unbounded(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<&[u8]>,
    stderr_policy: StderrPolicy,
) -> Result<Vec<u8>> {
    let _warning = crate::operation_time::Warning::start("local Git query");
    run_command_read_stdout_at(
        command,
        command_name,
        missing,
        input.map(|bytes| (bytes, MAX_BYTES)),
        QueryDeadline::Unbounded,
        stderr_policy,
        move |stdout| {
            let mut bytes = Vec::new();
            stdout.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

/// Exact raw evidence blob under its reader's already observed operation.
pub(super) fn evidence_blob_observed(
    root: &Path,
    oid: &str,
    bound: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    crate::task_sync::ledger::oid(oid)?;
    ensure!(
        limit > 0 && limit <= crate::task_sync::evidence::limits::MAX_PACK_BYTES,
        "invalid evidence Git blob bound"
    );
    let command = super::command(root, &["cat-file", "blob", oid]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        None,
        bound,
        StderrPolicy::RequireEmpty,
        u64::try_from(limit)?,
    )
}

/// Many blobs through one `cat-file --batch` process under one deadline: one
/// object id per input line, each answered by its header, bytes and newline.
/// With `sizes_only`, `--batch-check` answers each with its header alone.
pub(crate) fn batch_blobs_observed(
    root: &Path,
    input: &[u8],
    bound: Duration,
    output_limit: u64,
    stderr_policy: StderrPolicy,
    sizes_only: bool,
) -> Result<Vec<u8>> {
    #[cfg(test)]
    super::super::folder_counts::git_batch_metadata(input);
    let mode = if sizes_only {
        "--batch-check"
    } else {
        "--batch"
    };
    let command = super::command(root, &["cat-file", mode]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        Some((input, MAX_LISTING_BYTES)),
        bound,
        stderr_policy,
        output_limit,
    )
}

/// Resolve exact commit paths to object metadata in one query, without
/// opening blob bodies.
pub(crate) fn batch_path_metadata(
    root: &Path,
    input: &[u8],
    bound: Duration,
    output_limit: u64,
) -> Result<Vec<u8>> {
    #[cfg(test)]
    super::super::folder_counts::git_batch_metadata(input);
    let command = super::command(root, &["cat-file", "--batch-check"]);
    run_command_bounded(
        command,
        "cat-file",
        false,
        Some((input, MAX_LISTING_BYTES)),
        bound,
        StderrPolicy::RequireEmpty,
        output_limit.min(MAX_LISTING_BYTES),
    )
}

fn run_command_bounded(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    bound: Duration,
    stderr_policy: StderrPolicy,
    output_limit: u64,
) -> Result<Vec<u8>> {
    run_command_read_stdout(
        command,
        command_name,
        missing,
        input,
        bound,
        stderr_policy,
        move |stdout| {
            let mut bytes = Vec::new();
            stdout.take(output_limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > output_limit {
                return Err(Failure::OutputLimit.into());
            }
            let empty = bytes.is_empty();
            Ok((bytes, empty))
        },
    )
}

/// Drain a Git byte stream directly into the caller's bounded-memory consumer,
/// bounded by the caller's exact absolute `deadline` without re-anchoring a
/// remaining duration against a later clock read.
pub(crate) fn stream_command_until<T: Send + 'static>(
    command: std::process::Command,
    command_name: &str,
    deadline: Instant,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<T> + Send + 'static,
) -> Result<T> {
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        None,
        QueryDeadline::Absolute(deadline),
        stderr_policy,
        |stdout| read(stdout).map(|value| (value, false)),
    )
}

#[cfg(any(test, debug_assertions))]
pub(crate) fn stream_command_unbounded<T: Send + 'static>(
    command: std::process::Command,
    command_name: &str,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<T> + Send + 'static,
) -> Result<T> {
    run_command_read_stdout_at(
        command,
        command_name,
        false,
        None,
        QueryDeadline::Unbounded,
        stderr_policy,
        |stdout| read(stdout).map(|value| (value, false)),
    )
}

fn run_command_read_stdout<T: Send + 'static>(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    bound: Duration,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<(T, bool)> + Send + 'static,
) -> Result<T> {
    run_command_read_stdout_at(
        command,
        command_name,
        missing,
        input,
        QueryDeadline::Relative(bound),
        stderr_policy,
        read,
    )
}

#[cfg(test)]
use crate::committed_input::simulated_now;

#[cfg(test)]
fn simulated_remaining(deadline: QueryDeadline, sim_start: Option<Instant>) -> Option<Duration> {
    match deadline {
        QueryDeadline::Relative(bound) => {
            if let (Some(sim_start), Some(sim_now)) = (sim_start, simulated_now()) {
                return Some(if sim_now.saturating_duration_since(sim_start) >= bound {
                    Duration::ZERO
                } else {
                    Duration::MAX
                });
            }
            if crate::task_sync::exchange::test_support::wall_clock_deadlines_disabled() {
                return Some(Duration::MAX);
            }
            None
        }
        QueryDeadline::Absolute(end) => simulated_now().map(|sim_now| {
            if sim_now >= end {
                Duration::ZERO
            } else {
                Duration::MAX
            }
        }),
        QueryDeadline::Unbounded => Some(Duration::MAX),
    }
}

fn absolute_spawn_deadline(deadline: QueryDeadline) -> Option<Instant> {
    match deadline {
        QueryDeadline::Absolute(instant) => {
            #[cfg(test)]
            if simulated_now().is_some() {
                return None;
            }
            Some(instant)
        }
        QueryDeadline::Relative(_) => None,
        #[cfg(any(test, debug_assertions))]
        QueryDeadline::Unbounded => None,
    }
}

fn run_command_read_stdout_at<T: Send + 'static>(
    command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    deadline: QueryDeadline,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(ChildStdout) -> Result<(T, bool)> + Send + 'static,
) -> Result<T> {
    run_command_io(
        command,
        command_name,
        missing,
        input,
        deadline,
        stderr_policy,
        move |_, stdout| read(stdout),
    )
}

/// The worker alternates one path request and one reply. Reads and writes
/// share the same deadline, stderr policy and child cleanup as fixed queries.
pub(super) fn batch_task_paths<T: Send + 'static>(
    root: &Path,
    bound: Duration,
    visit: impl FnOnce(ChildStdin, ChildStdout) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut command = super::command(root, &["cat-file", "--batch=%(objecttype) %(objectsize)"]);
    command.stdin(Stdio::piped());
    run_command_io(
        command,
        "cat-file",
        false,
        None,
        QueryDeadline::Relative(bound),
        StderrPolicy::RequireEmpty,
        move |stdin, stdout| {
            visit(stdin.context("missing Git batch stdin")?, stdout).map(|value| (value, false))
        },
    )
}

fn run_command_io<T: Send + 'static>(
    mut command: std::process::Command,
    command_name: &str,
    missing: bool,
    input: Option<(&[u8], u64)>,
    deadline: QueryDeadline,
    stderr_policy: StderrPolicy,
    read: impl FnOnce(Option<ChildStdin>, ChildStdout) -> Result<(T, bool)> + Send + 'static,
) -> Result<T> {
    match deadline {
        QueryDeadline::Relative(bound) => {
            ensure!(
                !bound.is_zero() && bound <= crate::source::MAX_BUDGET,
                "invalid local Git query deadline"
            );
        }
        QueryDeadline::Absolute(end) => {
            #[cfg(test)]
            let now = simulated_now().unwrap_or_else(Instant::now);
            #[cfg(not(test))]
            let now = Instant::now();
            if now >= end {
                return Err(Failure::Deadline.into());
            }
        }
        #[cfg(any(test, debug_assertions))]
        QueryDeadline::Unbounded => {}
    }
    ensure!(
        input.is_none_or(|(bytes, limit)| bytes.len() as u64 <= limit),
        "Git admission input exceeded byte bound"
    );
    let real_start = Instant::now();
    #[cfg(test)]
    let sim_start = simulated_now();
    #[cfg(all(test, windows))]
    let (start, pending_poll) = test_clock::begin(command_name, real_start);
    #[cfg(not(all(test, windows)))]
    let start = real_start;
    let remaining_real = || {
        #[cfg(test)]
        if let Some(remaining) = simulated_remaining(deadline, sim_start) {
            return remaining;
        }
        match deadline {
            QueryDeadline::Relative(bound) => bound.saturating_sub(real_start.elapsed()),
            QueryDeadline::Absolute(end) => end.saturating_duration_since(Instant::now()),
            #[cfg(any(test, debug_assertions))]
            QueryDeadline::Unbounded => Duration::MAX,
        }
    };
    let remaining_now = || {
        #[cfg(test)]
        if let Some(remaining) = simulated_remaining(deadline, sim_start) {
            return remaining;
        }
        match deadline {
            QueryDeadline::Relative(bound) => bound.saturating_sub(start.elapsed()),
            QueryDeadline::Absolute(end) => end.saturating_duration_since(Instant::now()),
            #[cfg(any(test, debug_assertions))]
            QueryDeadline::Unbounded => Duration::MAX,
        }
    };
    if remaining_real().is_zero() {
        return Err(Failure::Deadline.into());
    }
    command.stdout(Stdio::piped());
    // The hardened command starts with stderr disabled. Both policies need
    // the bounded pipe: ErrorOnly preserves a failed command's diagnostic,
    // while RequireEmpty also refuses diagnostics from successful commands.
    command.stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    #[cfg(test)]
    BEFORE_QUERY.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(command_name);
        }
    });
    // Asynchronous reaping is used only for absolute-deadline read-only source
    // observations so they never hold the cached SQLite connection past the
    // shared deadline. Relative-deadline task-sync commands (including
    // mutating Git worktree operations under checkout locks) keep synchronous
    // child settlement before unwinding locks.
    let absolute_deadline = absolute_spawn_deadline(deadline);
    let reaper = if absolute_deadline.is_some() {
        Some(ensure_reaper()?)
    } else {
        None
    };
    let mut permits = acquire_pipe_worker_permits(
        2 + usize::from(input.is_some()) + usize::from(absolute_deadline.is_some()),
        &remaining_real,
    )?;
    if remaining_real().is_zero() {
        return Err(Failure::Deadline.into());
    }
    let mut child = if let Some(deadline_instant) = absolute_deadline {
        let launch_permit = permits
            .pop()
            .context("missing local Git launch worker permit")?;
        spawn_absolute_bounded(
            command,
            launch_permit,
            reaper.as_ref(),
            deadline_instant,
            &remaining_real,
        )?
    } else {
        command.spawn().context("start local Git admission query")?
    };
    let mut stderr_result = match child.stderr.take() {
        Some(stderr) => {
            let permit = permits.pop();
            let (sender, receiver) = std::sync::mpsc::channel();
            match std::thread::Builder::new()
                .name("engram-git-stderr".into())
                .spawn(move || {
                    let _permit = permit;
                    let mut bytes = Vec::new();
                    let result = stderr
                        .take(MAX_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map(|_| bytes);
                    let _ = sender.send(result);
                }) {
                Ok(_) => Some(receiver),
                Err(error) => {
                    terminate_and_reap(child, reaper.as_ref());
                    return Err(error).context("start local Git stderr reader");
                }
            }
        }
        None => None,
    };
    let input_result = if let Some((input, _)) = input {
        let input = input.to_vec();
        let Some(mut stdin) = child.stdin.take() else {
            terminate_and_reap(child, reaper.as_ref());
            anyhow::bail!("missing Git stdin");
        };
        let permit = permits.pop();
        let (sender, receiver) = std::sync::mpsc::channel();
        // A stalled stdin write must not bypass the existing child deadline.
        if let Err(error) = std::thread::Builder::new()
            .name("engram-git-stdin".into())
            .spawn(move || {
                let _permit = permit;
                let _ = sender.send(stdin.write_all(&input));
            })
        {
            terminate_and_reap(child, reaper.as_ref());
            return Err(error).context("start local Git stdin writer");
        }
        Some(receiver)
    } else {
        None
    };
    let stdin = child.stdin.take();
    let Some(stdout) = child.stdout.take() else {
        terminate_and_reap(child, reaper.as_ref());
        anyhow::bail!("missing Git stdout");
    };
    let permit = permits.pop();
    let (sender, receiver) = std::sync::mpsc::channel();
    if let Err(error) = std::thread::Builder::new()
        .name("engram-git-stdout".into())
        .spawn(move || {
            let _permit = permit;
            let _ = sender.send(read(stdin, stdout));
        })
    {
        terminate_and_reap(child, reaper.as_ref());
        return Err(error).context("start local Git stdout reader");
    }
    drop(permits);
    // When a test clock injects a pending poll, exercise wait_for_exit first so
    // the controlled deadline check fires before draining stdout. Otherwise wait
    // on stdout EOF first (instant wakeup when Git closes stdout and exits) so
    // short queries never stall on a 10-15ms try_wait sleep.
    #[cfg(all(test, windows))]
    let wait_first = pending_poll;
    #[cfg(not(all(test, windows)))]
    let wait_first = false;
    let (status, (output, empty)) = if wait_first {
        let status = match wait_for_exit(
            &mut child,
            &remaining_now,
            #[cfg(all(test, windows))]
            pending_poll,
        ) {
            Ok(status) => status,
            Err(error) => {
                terminate_and_reap(child, reaper.as_ref());
                return Err(error);
            }
        };
        let out = match receiver.recv_timeout(remaining_now()) {
            Ok(result) => result?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Err(Failure::Deadline.into()),
            Err(error) => return Err(error).context("Git stdout read did not complete"),
        };
        (status, out)
    } else {
        let out = match receiver.recv_timeout(remaining_now()) {
            Ok(result) => match result {
                Ok(out) => out,
                Err(error) => {
                    terminate_and_reap(child, reaper.as_ref());
                    return Err(error);
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                terminate_and_reap(child, reaper.as_ref());
                return Err(Failure::Deadline.into());
            }
            Err(error) => {
                terminate_and_reap(child, reaper.as_ref());
                return Err(error).context("Git stdout read did not complete");
            }
        };
        let status = match wait_for_exit(
            &mut child,
            &remaining_now,
            #[cfg(all(test, windows))]
            pending_poll,
        ) {
            Ok(status) => status,
            Err(error) => {
                terminate_and_reap(child, reaper.as_ref());
                return Err(error);
            }
        };
        (status, out)
    };
    if let Some(receiver) = input_result {
        receiver.recv_timeout(remaining_now())??;
    }
    let strict_stderr = if stderr_policy == StderrPolicy::RequireEmpty {
        let receiver = stderr_result
            .take()
            .ok_or_else(|| stderr_failure(command_name, b"stderr capture is missing"))?;
        Some(receive_stderr(&receiver, command_name, remaining_now())?)
    } else {
        None
    };
    if !(status.success() || (missing && status.code() == Some(1) && empty)) {
        let error = anyhow::Error::from(Failure::Nonzero {
            command: command_name.into(),
            code: status.code(),
        });
        if let Some(bytes) = strict_stderr {
            if !bytes.is_empty() {
                return Err(error.context(stderr_failure(command_name, &bytes)));
            }
        } else if let Some(receiver) = stderr_result {
            let bytes = receiver.recv_timeout(remaining_now())??;
            ensure!(
                bytes.len() as u64 <= MAX_BYTES,
                "Git admission error output exceeded byte bound"
            );
            if !bytes.is_empty() {
                return Err(error.context(error_context(command_name, &bytes)));
            }
        }
        return Err(error);
    }
    if let Some(stderr) = strict_stderr
        && !stderr.is_empty()
    {
        return Err(stderr_failure(command_name, &stderr).into());
    }
    Ok(output)
}

fn stderr_failure(command: &str, bytes: &[u8]) -> Failure {
    let text = String::from_utf8_lossy(bytes);
    let mut message = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("Git wrote diagnostic output")
        .to_owned();
    let mut end = message.len().min(1024);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message.truncate(end);
    Failure::Stderr {
        command: command.to_owned(),
        message,
    }
}

// Worktree creation writes progress before its actual fatal diagnostic. Keep
// bounded multiline context, including the tail, without replacing Nonzero's
// typed cause or treating successful progress output as a failed admission.
fn error_context(command: &str, bytes: &[u8]) -> String {
    const LIMIT: usize = 4096;
    const MARKER: &str = "\n[diagnostic truncated]\n";
    let text = String::from_utf8_lossy(bytes);
    let message = if text.len() <= LIMIT {
        text.into_owned()
    } else {
        let mut head = 1024;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = text.len() - (LIMIT - head - MARKER.len());
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        format!("{}{}{}", &text[..head], MARKER, &text[tail..])
    };
    format!("local Git query {command} failed: {message}")
}

fn receive_stderr(
    receiver: &std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    command: &str,
    remaining: Duration,
) -> Result<Vec<u8>> {
    use std::sync::mpsc::RecvTimeoutError;
    let bytes = match receiver.recv_timeout(remaining) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            return Err(
                stderr_failure(command, format!("stderr read failed: {error}").as_bytes()).into(),
            );
        }
        Err(RecvTimeoutError::Timeout) => return Err(Failure::Deadline.into()),
        Err(RecvTimeoutError::Disconnected) => {
            return Err(stderr_failure(command, b"stderr read did not complete").into());
        }
    };
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Failure::OutputLimit.into());
    }
    Ok(bytes)
}

/// Maximum outstanding Git pipe-worker threads across this process.
/// Each permit is held until its reader/writer thread exits when the pipe
/// closes, so sustained uninterruptible I/O cannot exhaust OS threads across
/// repeated timed-out queries while healthy concurrent bursts wait up to their
/// existing query deadline for permits to free.
const MAX_OUTSTANDING_PIPE_WORKERS: usize = 64;

#[derive(Debug)]
struct PipeWorkerPool {
    active: std::sync::Mutex<usize>,
    available: std::sync::Condvar,
}

impl PipeWorkerPool {
    const fn new() -> Self {
        Self {
            active: std::sync::Mutex::new(0),
            available: std::sync::Condvar::new(),
        }
    }
}

static PIPE_WORKERS: PipeWorkerPool = PipeWorkerPool::new();

#[derive(Debug)]
struct PipeWorkerPermit(&'static PipeWorkerPool);

impl Drop for PipeWorkerPermit {
    fn drop(&mut self) {
        let mut active = self
            .0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        self.0.available.notify_all();
    }
}

fn acquire_pipe_worker_permits(
    count: usize,
    remaining_now: &impl Fn() -> Duration,
) -> Result<Vec<PipeWorkerPermit>> {
    acquire_pipe_worker_permits_on(
        &PIPE_WORKERS,
        MAX_OUTSTANDING_PIPE_WORKERS,
        count,
        remaining_now,
    )
}

fn acquire_pipe_worker_permits_on(
    pool: &'static PipeWorkerPool,
    cap: usize,
    count: usize,
    remaining_now: &impl Fn() -> Duration,
) -> Result<Vec<PipeWorkerPermit>> {
    acquire_pipe_worker_permits_with_wait(pool, cap, count, remaining_now, |active, left| {
        let (guard, result) = pool
            .available
            .wait_timeout(active, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard, result.timed_out())
    })
}

fn acquire_pipe_worker_permits_with_wait(
    pool: &'static PipeWorkerPool,
    cap: usize,
    count: usize,
    remaining_now: &impl Fn() -> Duration,
    mut wait: impl FnMut(
        std::sync::MutexGuard<'_, usize>,
        Duration,
    ) -> (std::sync::MutexGuard<'_, usize>, bool),
) -> Result<Vec<PipeWorkerPermit>> {
    ensure!(
        count <= cap,
        "local Git query requires {count} pipe workers, exceeding cap {cap}"
    );
    let mut active = pool
        .active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let left = remaining_now();
        if left.is_zero() {
            return Err(Failure::Deadline.into());
        }
        if let Some(next) = active.checked_add(count)
            && next <= cap
        {
            *active = next;
            return Ok((0..count).map(|_| PipeWorkerPermit(pool)).collect());
        }
        let (guard, timed_out) = wait(active, left);
        active = guard;
        if timed_out && remaining_now().is_zero() {
            return Err(Failure::Deadline.into());
        }
    }
}

enum LaunchState<T> {
    Pending,
    Ready(std::io::Result<Option<T>>),
    Abandoned,
}

struct LaunchHandoff<T> {
    state: std::sync::Mutex<LaunchState<T>>,
    ready: std::sync::Condvar,
}

fn run_before_deadline<T>(
    now: impl FnOnce() -> Instant,
    deadline: Instant,
    spawn: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    if now() >= deadline {
        return Ok(None);
    }
    spawn().map(Some)
}

/// Launches an absolute-deadline Git subprocess on a bounded worker so a
/// stalled OS process launch cannot pin the caller past its shared deadline.
/// The worker checks the real deadline before spawning and synchronizes child
/// ownership through a mutex-protected handoff state, guaranteeing that any
/// unclaimed child is terminated and reaped on every schedule.
fn spawn_absolute_bounded(
    mut command: std::process::Command,
    permit: PipeWorkerPermit,
    reaper: Option<&ReaperHandle>,
    deadline: Instant,
    remaining_real: &(impl Fn() -> Duration + ?Sized),
) -> Result<Child> {
    let late_reaper = reaper.cloned();
    let child = spawn_bounded_with(
        permit,
        remaining_real,
        move || run_before_deadline(Instant::now, deadline, move || command.spawn()),
        |handoff| {
            let mut guard = handoff
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut timed_out = false;
            while matches!(*guard, LaunchState::Pending) {
                let left = remaining_real();
                if left.is_zero() {
                    timed_out = true;
                    break;
                }
                let (next, wait_result) = handoff
                    .ready
                    .wait_timeout(guard, left)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next;
                if wait_result.timed_out() && remaining_real().is_zero() {
                    timed_out = true;
                    break;
                }
            }
            (guard, timed_out)
        },
        move |late| terminate_and_reap(late, late_reaper.as_ref()),
    )?;
    if remaining_real().is_zero() {
        terminate_and_reap(child, reaper);
        return Err(Failure::Deadline.into());
    }
    Ok(child)
}

fn spawn_bounded_with<T: Send + 'static>(
    permit: PipeWorkerPermit,
    remaining_real: &(impl Fn() -> Duration + ?Sized),
    spawn: impl FnOnce() -> std::io::Result<Option<T>> + Send + 'static,
    wait: impl for<'a> FnOnce(&'a LaunchHandoff<T>) -> (std::sync::MutexGuard<'a, LaunchState<T>>, bool),
    on_late: impl Fn(T) + Send + Sync + 'static,
) -> Result<T> {
    if remaining_real().is_zero() {
        return Err(Failure::Deadline.into());
    }
    let handoff = std::sync::Arc::new(LaunchHandoff {
        state: std::sync::Mutex::new(LaunchState::Pending),
        ready: std::sync::Condvar::new(),
    });
    let on_late = std::sync::Arc::new(on_late);
    let worker_handoff = std::sync::Arc::clone(&handoff);
    let worker_on_late = std::sync::Arc::clone(&on_late);
    std::thread::Builder::new()
        .name("engram-git-spawn".into())
        .spawn(move || {
            let _permit = permit;
            let result = spawn();
            let mut guard = worker_handoff
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(*guard, LaunchState::Abandoned) {
                drop(guard);
                if let Ok(Some(late)) = result {
                    worker_on_late(late);
                }
                return;
            }
            *guard = LaunchState::Ready(result);
            worker_handoff.ready.notify_one();
        })
        .context("start local Git launch worker")?;
    // Sample remaining time after thread creation so thread-start delay cannot
    // extend the caller's wait past its real deadline.
    if remaining_real().is_zero() {
        let previous = {
            let mut guard = handoff
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *guard, LaunchState::Abandoned)
        };
        if let LaunchState::Ready(Ok(Some(late))) = previous {
            on_late(late);
        }
        return Err(Failure::Deadline.into());
    }
    let (mut guard, timed_out) = wait(&handoff);
    let previous = std::mem::replace(&mut *guard, LaunchState::Abandoned);
    drop(guard);
    match previous {
        LaunchState::Ready(Ok(Some(child))) if !timed_out => Ok(child),
        LaunchState::Ready(Ok(Some(late))) => {
            on_late(late);
            Err(Failure::Deadline.into())
        }
        LaunchState::Ready(Ok(None)) | LaunchState::Pending | LaunchState::Abandoned => {
            Err(Failure::Deadline.into())
        }
        LaunchState::Ready(Err(error)) if !timed_out => {
            Err(error).context("start local Git admission query")
        }
        LaunchState::Ready(Err(_)) => Err(Failure::Deadline.into()),
    }
}

struct ReaperState {
    generation: u64,
    sender: std::sync::mpsc::Sender<Child>,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct ReaperSlot {
    next_generation: u64,
    current: Option<ReaperState>,
}

impl ReaperSlot {
    const fn new() -> Self {
        Self {
            next_generation: 1,
            current: None,
        }
    }
}

static REAPER: std::sync::Mutex<ReaperSlot> = std::sync::Mutex::new(ReaperSlot::new());

#[derive(Clone)]
pub(super) struct ReaperHandle {
    generation: u64,
    sender: std::sync::mpsc::Sender<Child>,
}

/// Ensures the shared background reaper thread is running before spawning a
/// bounded Git child. A failed thread creation is never cached, so later
/// queries can retry once OS thread resources recover.
pub(super) fn ensure_reaper() -> Result<ReaperHandle> {
    ensure_reaper_on(&REAPER, spawn_reaper_thread)
}

fn ensure_reaper_on(
    slot: &std::sync::Mutex<ReaperSlot>,
    spawn: impl FnOnce() -> std::io::Result<(
        std::sync::mpsc::Sender<Child>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )>,
) -> Result<ReaperHandle> {
    use std::sync::atomic::Ordering;
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(state) = guard.current.as_ref()
        && state.alive.load(Ordering::Acquire)
    {
        return Ok(ReaperHandle {
            generation: state.generation,
            sender: state.sender.clone(),
        });
    }
    let (sender, alive) = spawn().context("start local Git child reaper")?;
    let generation = guard.next_generation;
    guard.next_generation = guard.next_generation.wrapping_add(1).max(1);
    let handle = ReaperHandle {
        generation,
        sender: sender.clone(),
    };
    guard.current = Some(ReaperState {
        generation,
        sender,
        alive,
    });
    Ok(handle)
}

fn clear_reaper(slot: &std::sync::Mutex<ReaperSlot>, generation: u64) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard
        .current
        .as_ref()
        .is_some_and(|state| state.generation == generation)
    {
        guard.current = None;
    }
}

fn spawn_reaper_thread() -> std::io::Result<(
    std::sync::mpsc::Sender<Child>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
)> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    struct MarkDead(Arc<AtomicBool>);
    impl Drop for MarkDead {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let (sender, receiver) = std::sync::mpsc::channel::<Child>();
    let alive = Arc::new(AtomicBool::new(true));
    let thread_alive = Arc::clone(&alive);
    std::thread::Builder::new()
        .name("engram-git-reaper".into())
        .spawn(move || {
            let _dead = MarkDead(thread_alive);
            let mut pending: Vec<Child> = Vec::new();
            loop {
                if pending.is_empty() {
                    match receiver.recv() {
                        Ok(child) => pending.push(child),
                        Err(_) => break,
                    }
                } else {
                    match receiver.recv_timeout(Duration::from_millis(50)) {
                        Ok(child) => pending.push(child),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            for mut child in pending.drain(..) {
                                let _ = child.wait();
                            }
                            break;
                        }
                    }
                }
                while let Ok(child) = receiver.try_recv() {
                    pending.push(child);
                }
                pending.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            }
        })?;
    Ok((sender, alive))
}

/// Terminates `child` and, when an async `reaper` is provided for a read-only
/// absolute-deadline query, hands it off so callers never block past an
/// already-spent deadline when the OS delays process exit. Relative-deadline
/// commands (which may hold checkout mutation locks) settle `child` inline
/// before returning.
pub(super) fn terminate_and_reap(mut child: Child, reaper: Option<&ReaperHandle>) {
    let _ = child.kill();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let Some(reaper) = reaper else {
        let _ = child.wait();
        return;
    };
    if let Err(err) = reaper.sender.send(child) {
        clear_reaper(&REAPER, reaper.generation);
        let mut child = err.0;
        let _ = child.wait();
    }
}

fn wait_for_exit(
    child: &mut Child,
    remaining_now: &impl Fn() -> Duration,
    #[cfg(all(test, windows))] mut pending_poll: bool,
) -> Result<ExitStatus> {
    let mut polls = 0u32;
    wait_until_exit(
        || {
            #[cfg(all(test, windows))]
            if std::mem::take(&mut pending_poll) {
                return Ok(None);
            }
            child.try_wait()
        },
        remaining_now,
        || {
            polls = polls.saturating_add(1);
            let left = remaining_now();
            if left.is_zero() {
                return;
            }
            match polls {
                1..=4 => std::thread::yield_now(),
                5..=8 => std::thread::sleep(left.min(Duration::from_millis(1))),
                _ => std::thread::sleep(left.min(Duration::from_millis(10))),
            }
        },
    )
}

pub(crate) fn wait_until_exit<T>(
    mut poll: impl FnMut() -> std::io::Result<Option<T>>,
    mut remaining: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
) -> Result<T> {
    loop {
        match poll() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if !remaining().is_zero() => pause(),
            Ok(None) => return Err(Failure::Deadline.into()),
            Err(error) => return Err(error).context("local Git query failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_stderr_is_not_usable_input() {
        const ENV: &str = "ENGRAM_GIT_QUERY_STDERR_TEST";
        if let Ok(mode) = std::env::var(ENV) {
            if mode == "stderr" {
                eprintln!("error: child path: Filename too long");
            } else if mode == "long" {
                eprintln!("{}\nsecond line", "🙂".repeat(1024));
            } else if mode == "failure" {
                eprintln!("Preparing worktree (new branch 'engram-data')");
                eprintln!("{}", "🙂".repeat(2048));
                eprintln!("fatal: cannot create data worktree: diagnostic fixture");
                std::process::exit(7);
            }
            return;
        }
        let child = |mode| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact",
                "task_sync::git::query::tests::successful_stderr_is_not_usable_input",
                "--nocapture",
            ]);
            command.env(ENV, mode).stderr(Stdio::piped());
            command
        };
        let run = |mode, policy| run_command_unbounded(child(mode), "status", false, None, policy);
        assert!(run("stderr", StderrPolicy::ErrorOnly).is_ok());
        let error = run("stderr", StderrPolicy::RequireEmpty).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Stderr { .. })
        ));
        assert!(error.to_string().contains("Filename too long"));
        assert!(run("empty", StderrPolicy::RequireEmpty).is_ok());
        let error = run("long", StderrPolicy::RequireEmpty).unwrap_err();
        let Some(Failure::Stderr { message, .. }) = error.downcast_ref::<Failure>() else {
            panic!("expected a named stderr refusal: {error}");
        };
        assert_eq!(message.len(), 1024);
        assert!(!message.contains("second line"));
        // Exercise the hardened constructor's disabled stderr, rather than
        // relying on a caller that already happened to request a pipe.
        let mut command = child("failure");
        command.stderr(Stdio::null());
        let error =
            run_command_unbounded(command, "worktree", false, None, StderrPolicy::ErrorOnly)
                .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Nonzero { code: Some(7), .. })
        ));
        assert!(format!("{error:#}").contains("diagnostic fixture"));
        assert!(error.to_string().contains("Preparing worktree"));
        assert!(error.to_string().contains("[diagnostic truncated]"));
        assert!(error.to_string().len() <= 4096 + "local Git query worktree failed: ".len());
    }

    #[test]
    fn stderr_requires_complete_bounded_delivery() {
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(sender);
        let error = receive_stderr(&receiver, "status", Duration::from_secs(1)).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Stderr { .. })
        ));

        let (_sender, receiver) = std::sync::mpsc::channel();
        let error = receive_stderr(&receiver, "status", Duration::ZERO).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));

        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(Ok(vec![b'x'; usize::try_from(MAX_BYTES).unwrap() + 1]))
            .unwrap();
        let error = receive_stderr(&receiver, "status", Duration::from_secs(1)).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::OutputLimit)
        ));
    }

    #[test]
    fn pipe_worker_permits_wait_enforce_cap_and_release_on_drop() {
        static TEST_POOL: PipeWorkerPool = PipeWorkerPool::new();
        let held = acquire_pipe_worker_permits_on(&TEST_POOL, 4, 4, &|| Duration::from_secs(1))
            .expect("reserve isolated pipe-worker cap");
        let exhausted = acquire_pipe_worker_permits_on(&TEST_POOL, 4, 1, &|| Duration::ZERO)
            .expect_err("zero remaining budget must fail with deadline");
        assert!(matches!(
            exhausted.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));

        // Exercise controlled budget expiry after one wait without real timers.
        let checks = std::cell::Cell::new(0usize);
        let mut waits = 0usize;
        let expired = acquire_pipe_worker_permits_with_wait(
            &TEST_POOL,
            4,
            1,
            &|| {
                let n = checks.get();
                checks.set(n + 1);
                if n == 0 {
                    Duration::from_secs(5)
                } else {
                    Duration::ZERO
                }
            },
            |guard, left| {
                assert_eq!(left, Duration::from_secs(5));
                waits += 1;
                (guard, true)
            },
        )
        .expect_err("spent budget after wait must fail with deadline");
        assert_eq!(waits, 1);
        assert!(matches!(
            expired.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));

        // Exercise a real Condvar::wait waiter with no wall-clock timeout:
        // entered_tx fires while holding TEST_POOL.active, so drop(held) cannot
        // lock TEST_POOL.active until the waiter has parked in Condvar::wait,
        // and only Drop's real Condvar::notify_all wakes the waiter.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut signaled = false;
            let acquired = acquire_pipe_worker_permits_with_wait(
                &TEST_POOL,
                4,
                2,
                &|| Duration::from_secs(5),
                |active, left| {
                    assert_eq!(left, Duration::from_secs(5));
                    if !signaled {
                        signaled = true;
                        entered_tx.send(()).unwrap();
                    }
                    let guard = TEST_POOL.available.wait(active).unwrap();
                    (guard, false)
                },
            )
            .expect("waiter acquires permits once released");
            assert!(signaled, "waiter must have entered the full-pool wait");
            assert_eq!(acquired.len(), 2);
            drop(acquired);
        });
        entered_rx.recv().unwrap();
        drop(held);
        waiter.join().unwrap();

        let after = acquire_pipe_worker_permits_on(&TEST_POOL, 4, 3, &|| Duration::from_secs(1))
            .expect("permits released on drop");
        drop(after);
        // Even if permits free during the wait, waking up after the budget has
        // expired must refuse with Failure::Deadline instead of granting slots.
        let held_for_race =
            acquire_pipe_worker_permits_on(&TEST_POOL, 4, 4, &|| Duration::from_secs(1))
                .expect("reserve permits for post-wakeup expiry test");
        let mut held_race = Some(held_for_race);
        let race_checks = std::cell::Cell::new(0usize);
        let raced = acquire_pipe_worker_permits_with_wait(
            &TEST_POOL,
            4,
            1,
            &|| {
                let n = race_checks.get();
                race_checks.set(n + 1);
                if n == 0 {
                    Duration::from_secs(5)
                } else {
                    Duration::ZERO
                }
            },
            |guard, _| {
                drop(guard);
                drop(held_race.take());
                (TEST_POOL.active.lock().unwrap(), false)
            },
        )
        .expect_err("waking up with zero budget must not grant freed permits");
        assert!(matches!(
            raced.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));
        assert_eq!(*TEST_POOL.active.lock().unwrap(), 0);
    }

    #[test]
    fn reaper_initialization_retries_after_failure_and_after_exit() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        let slot: Mutex<ReaperSlot> = Mutex::new(ReaperSlot::new());
        let first = ensure_reaper_on(&slot, || {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "transient thread limit",
            ))
        });
        assert!(first.is_err());
        assert!(slot.lock().unwrap().current.is_none());

        let alive_first = Arc::new(AtomicBool::new(true));
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let handle1 = ensure_reaper_on(&slot, || Ok((tx1, Arc::clone(&alive_first))))
            .expect("retry succeeds once thread resources recover");
        let reused = ensure_reaper_on(&slot, || -> std::io::Result<_> {
            panic!("cached live reaper must be reused without respawning")
        })
        .expect("live reaper reused");
        assert_eq!(handle1.generation, reused.generation);

        // Clearing a failed generation and installing a replacement must never
        // reuse the cleared generation, so a second stale clear cannot evict
        // the live replacement.
        clear_reaper(&slot, handle1.generation);
        assert!(slot.lock().unwrap().current.is_none());
        let alive_second = Arc::new(AtomicBool::new(true));
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let handle2 = ensure_reaper_on(&slot, || Ok((tx2, Arc::clone(&alive_second))))
            .expect("replacement installed after clear");
        assert_ne!(handle1.generation, handle2.generation);
        clear_reaper(&slot, handle1.generation);
        assert_eq!(
            slot.lock().unwrap().current.as_ref().map(|s| s.generation),
            Some(handle2.generation),
            "stale clear from prior generation must not evict live replacement"
        );

        alive_second.store(false, Ordering::Release);
        let alive_third = Arc::new(AtomicBool::new(true));
        let (tx3, _rx3) = std::sync::mpsc::channel();
        let handle3 = ensure_reaper_on(&slot, || Ok((tx3, Arc::clone(&alive_third))))
            .expect("dead reaper is replaced before admitting a new child");
        assert_ne!(handle2.generation, handle3.generation);
    }

    #[test]
    fn absolute_spawn_timeout_returns_deadline_and_reaps_late_child() {
        static TEST_SPAWN_POOL: PipeWorkerPool = PipeWorkerPool::new();
        let acquire_one = || {
            acquire_pipe_worker_permits_with_wait(
                &TEST_SPAWN_POOL,
                2,
                1,
                &|| Duration::from_secs(1),
                |guard, _| (guard, false),
            )
            .expect("acquire single launch permit")
            .pop()
            .expect("launch permit")
        };
        let wait_pool_empty = || {
            let mut active = TEST_SPAWN_POOL.active.lock().unwrap();
            while *active != 0 {
                active = TEST_SPAWN_POOL.available.wait(active).unwrap();
            }
        };

        // Schedule 1: worker stores `Ready(Ok(Some("raced-child")))` in the
        // handoff slot BEFORE the caller wakes with `timed_out = true`.
        // Caller must still settle the unclaimed child via `on_late`.
        let (reaped_tx, reaped_rx) = std::sync::mpsc::channel();
        let error = spawn_bounded_with(
            acquire_one(),
            &|| Duration::from_secs(1),
            || Ok(Some("raced-child")),
            |handoff| {
                let mut guard = handoff.state.lock().unwrap();
                while matches!(*guard, LaunchState::Pending) {
                    guard = handoff.ready.wait(guard).unwrap();
                }
                (guard, true)
            },
            move |late| {
                reaped_tx.send(late).expect("report raced child settled");
            },
        )
        .expect_err("timed-out wait must return Failure::Deadline even if child arrived");
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));
        assert_eq!(
            reaped_rx.recv().expect("raced child settled"),
            "raced-child"
        );
        wait_pool_empty();

        // Schedule 2: caller times out while `Pending` and marks `Abandoned`
        // before worker completes; worker observes `Abandoned` and calls `on_late`.
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (late_reaped_sender, late_reaped_receiver) = std::sync::mpsc::channel();
        let error2 = spawn_bounded_with(
            acquire_one(),
            &|| Duration::from_secs(1),
            move || {
                release_rx.recv().expect("release late worker");
                Ok(Some("late-child"))
            },
            |handoff| (handoff.state.lock().unwrap(), true),
            move |late| {
                late_reaped_sender
                    .send(late)
                    .expect("report late child settled");
            },
        )
        .expect_err("pending timeout must return Failure::Deadline");
        assert!(matches!(
            error2.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));
        release_tx.send(()).expect("let late worker finish");
        assert_eq!(
            late_reaped_receiver.recv().expect("late child settled"),
            "late-child"
        );
        wait_pool_empty();

        // Schedule 3: remaining time expires after thread creation (before wait);
        // caller returns Deadline immediately without waiting and worker releases.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let error3 = spawn_bounded_with(
            acquire_one(),
            &|| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                }
            },
            || Ok(None::<&'static str>),
            |_| panic!("wait must not run when budget expired during thread creation"),
            |_| {},
        )
        .expect_err("post-thread-spawn expiry must return Failure::Deadline");
        assert!(matches!(
            error3.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));
        wait_pool_empty();

        // Schedule 4: overdue worker pre-spawn check (`run_before_deadline`)
        // skips the spawn closure completely under a deterministic wait with
        // no real Condvar timeout.
        let spawn_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_flag = std::sync::Arc::clone(&spawn_called);
        let overdue = Instant::now();
        let error4 = spawn_bounded_with(
            acquire_one(),
            &|| Duration::from_secs(1),
            move || {
                run_before_deadline(
                    || overdue,
                    overdue,
                    move || {
                        worker_flag.store(true, std::sync::atomic::Ordering::Release);
                        Ok("must-not-spawn")
                    },
                )
            },
            |handoff| {
                let mut guard = handoff.state.lock().unwrap();
                while matches!(*guard, LaunchState::Pending) {
                    guard = handoff.ready.wait(guard).unwrap();
                }
                (guard, false)
            },
            |_| panic!("overdue worker must not spawn a child to reap"),
        )
        .expect_err("overdue worker must skip spawn and return Failure::Deadline");
        assert!(matches!(
            error4.downcast_ref::<Failure>(),
            Some(Failure::Deadline)
        ));
        assert!(
            !spawn_called.load(std::sync::atomic::Ordering::Acquire),
            "overdue worker must never invoke spawn"
        );
        wait_pool_empty();
    }
}

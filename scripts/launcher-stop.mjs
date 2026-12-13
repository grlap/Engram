import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { appendFileSync, closeSync, existsSync, linkSync, lstatSync, mkdirSync, openSync, readdirSync, readFileSync, readlinkSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { constants as osConstants } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { asOneOperation, insideOperation, namedIfSlow, nextAttempt, operationMinimumMs, warnAfterMs, warningSink, warnWhileBlocking, warnWhileRunning } from "./operation-warning.mjs";

export const stopProtocol = "windows-job-v1";
export const posixStopProtocol = "posix-group-v1";
const runToken = /^test-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/u;
// A run record or receipt read that returns after ten seconds is named as it returns.
const read = (path) => namedIfSlow("run record read", () => JSON.parse(readFileSync(path, "utf8")));
const terminal = (result) => ["passed", "failed"].includes(result.state)
  && Boolean(result.ended) && Number.isInteger(result.exitCode);
const refused = (message) => Object.assign(new Error(message), { reason: "stop-refused", safeCompletionText: message });
const invalidStopRequest = (message) => Object.assign(new Error(message), {
  reason: "stop-request-invalid", safeCompletionText: "stop-request-invalid",
});
const unreadableStopRequest = (error) => Object.assign(new Error(`cannot read stop request: ${error.code ?? "unknown"}`), {
  reason: "stop-request-unreadable", safeCompletionText: "stop-request-unreadable", cause: error,
});
const transientReadError = (error) => ["EPERM", "EACCES", "EBUSY"].includes(error?.code);
const pause = (ms) => new Promise((done) => setTimeout(done, ms));
function text(value, name, maximum) {
  if (typeof value !== "string" || !value.trim() || Buffer.byteLength(value) > maximum || /[\x00-\x1f\x7f]/u.test(value)) {
    throw refused(`${name} must be nonblank, single-line text of at most ${maximum} bytes`);
  }
  return value;
}
export function readStopIntent(runDir, runId, protocol = stopProtocol) {
  const path = join(runDir, "stop.request.json");
  let intent;
  // Read without its own warning: the stop controller's read episode and the
  // stop request publication each name this read once.
  try { intent = JSON.parse(readFileSync(path, "utf8")); }
  catch (error) {
    if (error?.code === "ENOENT") return null;
    if (error instanceof SyntaxError) throw invalidStopRequest("malformed stop request");
    throw error;
  }
  if (intent === null || typeof intent !== "object" || Array.isArray(intent)
    || intent.runId !== runId || intent.protocol !== protocol || typeof intent.id !== "string"
    || !Number.isFinite(Date.parse(intent.requestedAt))) throw invalidStopRequest("malformed stop request");
  try { text(intent.actor, "actor", 256); text(intent.reason, "reason", 2000); }
  catch { throw invalidStopRequest("malformed stop request"); }
  return intent;
}
// A removal another program refuses for a moment, such as a scanner holding
// the file, is retried for the shared monotonic minute, named once after ten
// seconds. `attempts` only caps the tries a caller allows.
export async function removeWithRetry(path, { remove = rmSync, windowMs = operationMinimumMs, attempts = Infinity,
  delayMs = 25, now = () => performance.now(), operation = "file removal", warnAfter = warnAfterMs, ...options } = {}) {
  const started = now();
  const settled = warnWhileRunning(operation, { after: warnAfter, now });
  try {
    for (let attempt = 1; ; attempt += 1) {
      try { remove(path, options); return; }
      catch (error) {
        if (!["EPERM", "EACCES", "EBUSY"].includes(error.code) || attempt >= attempts
          || now() - started >= windowMs) throw error;
        await pause(delayMs);
      }
    }
  } finally { settled(); }
}
export async function withStopLock(runDir, action, { remove = rmSync, open = openSync, acquireWindowMs = operationMinimumMs, releaseWindowMs = operationMinimumMs,
  onReleaseError = (error) => process.stderr.write(`stop lock removal failed: ${error.code ?? "unknown"}\n`) } = {}) {
  const path = join(runDir, "stop.control.lock");
  // Product behaviour: how long a stop or a terminal save waits on this lock.
  // The monotonic clock, so a wall-clock step cannot end the wait early.
  const deadline = performance.now() + acquireWindowMs;
  const settled = warnWhileRunning("stop control lock wait");
  try {
    while (true) {
      try { closeSync(open(path, "wx", 0o600)); break; }
      catch (error) {
        if (!["EEXIST", "EPERM", "EACCES", "EBUSY"].includes(error.code)) throw error;
        if (performance.now() >= deadline) throw Object.assign(refused(`stop control is busy; retained lock: ${path}`), { stopLockTimeout: true });
        await pause(25);
      }
    }
  } finally { settled(); }
  try { return await action(); }
  finally {
    // A transient scanner refusal must not cost a committed result. A retained
    // lock is reported, never deleted on an unsafe guess about its owner.
    try { await removeWithRetry(path, { remove, windowMs: releaseWindowMs, operation: "stop control lock release" }); }
    catch (error) { onReleaseError(error); }
  }
}

// Only publishes intent. A request receipt never asserts that a process ended.
// There is deliberately no PID input or signal sent by this caller.
export async function requestStop(runId, {
  root, actor, reason, now = () => new Date(), remove = rmSync, removeAttempts = Infinity, removeDelayMs = 25,
}) {
  if (!runToken.test(runId ?? "")) throw refused("stop requires a test run id, not a path or PID");
  text(actor, "actor", 256); text(reason, "reason", 2000);
  // A Git subprocess, and the probe of the directory it names, can be slow on
  // a busy host; the lookup is named once after ten seconds.
  const { git, runDir, exists } = warnWhileBlocking("run directory lookup", () => {
    const git = spawnSync("git", ["rev-parse", "--path-format=absolute", "--git-path", "review-runs"],
      { cwd: root, encoding: "utf8", windowsHide: true });
    if (git.error || git.status !== 0) return { git };
    const runDir = join(git.stdout.trim(), runId);
    return { git, runDir, exists: existsSync(runDir) };
  });
  if (git.error || git.status !== 0) throw refused("cannot resolve this worktree's run directory");
  if (!exists) throw refused(`run does not exist in this worktree: ${runId}`);
  return withStopLock(runDir, async () => {
    // Reading the run's records and publishing the intent is one operation,
    // named once if it passes ten seconds; the temporary cleanup after it
    // names its own wait.
    let outcome, temporary, published = false, cleanupWarning;
    try {
      outcome = await asOneOperation("stop request publication", () => {
        const request = read(join(runDir, "request.json"));
        const result = read(join(runDir, "results.json"));
        if (request.runId !== runId || result.runId !== runId || resolve(request.root) !== resolve(root)) {
          throw refused("run records do not identify this worktree and run id");
        }
        if (terminal(result)) return { settled: { requested: false, terminal: true, result, runDir } };
        const windows = request.stopProtocol === stopProtocol && request.full === true;
        const posix = request.stopProtocol === posixStopProtocol;
        if ((!windows && !posix) || request.detached !== true) {
          throw refused("run has no owned Windows job or POSIX process-group supervisor; legacy and unsupported runs cannot be stopped");
        }
        const prior = readStopIntent(runDir, runId, request.stopProtocol);
        if (prior) return { settled: { requested: true, duplicate: true, intent: prior, runDir } };
        const intent = { protocol: request.stopProtocol, runId, id: randomUUID(), actor, reason, requestedAt: now().toISOString() };
        temporary = join(runDir, `stop-${intent.id}.tmp`);
        writeFileSync(temporary, `${JSON.stringify(intent)}\n`, { flag: "wx", mode: 0o600 });
        try { linkSync(temporary, join(runDir, "stop.request.json")); }
        catch (error) { throw refused(`cannot retain stop intent on this filesystem: ${error.code ?? "unknown"}`); }
        published = true;
        return { intent };
      });
    } finally {
      if (temporary) {
        try { await removeWithRetry(temporary, { remove, attempts: removeAttempts, delayMs: removeDelayMs, force: true,
          operation: "stop temporary cleanup" }); }
        catch (error) {
          if (published) cleanupWarning = `stop temporary cleanup failed after publication: ${error.code ?? "unknown"}`;
        }
      }
    }
    if (outcome.settled) return outcome.settled;
    return { requested: true, duplicate: false, intent: outcome.intent, runDir, ...(cleanupWarning ? { warning: cleanupWarning } : {}) };
  }, { remove });
}

// A stop intent that cannot be read for a moment, as when a scanner holds the
// file, is retried: only one unreadable for the shared minute ends the run,
// with one warning after ten seconds. A readable intent acts at once.
export function stopController(runDir, request, { readIntent = readStopIntent, retryWindowMs = operationMinimumMs,
  retryDelayMs = 100, now = () => performance.now(), warn = (text) => { try { warningSink.write(text); } catch { /* never fails the run */ } } } = {}) {
  let intent = null, cancel = null, failure = null, failingSince = null, warned = false;
  const inspect = () => {
    if (intent || failure) return intent;
    // Checked whenever an episode's time is read, on a refusal, on the read
    // that ends it and at the end of the window, so one that lasted ten
    // seconds or more is named once.
    const warnOnce = (failing) => {
      if (warned || failing < warnAfterMs) return;
      warned = true;
      warn(`warning: stop request read is still running after 10 seconds; attempt=${nextAttempt()}; elapsed_ms=${Math.round(failing)}\n`);
    };
    // An episode starts with its first read, so one slow read counts too.
    const began = now();
    try {
      intent = readIntent(runDir, request.runId, request.stopProtocol ?? stopProtocol);
      // A read that succeeds ends the episode; a later one starts afresh.
      warnOnce(now() - (failingSince ?? began));
      failingSince = null;
      warned = false;
    } catch (error) {
      if (transientReadError(error)) {
        failingSince ??= began;
        const failing = now() - failingSince;
        warnOnce(failing);
        if (failing >= retryWindowMs) failure = unreadableStopRequest(error);
      } else {
        // A permanent error, alone or after transient refusals, ends the episode.
        warnOnce(now() - (failingSince ?? began));
        failure = error.reason ? error : unreadableStopRequest(error);
      }
    }
    if (intent || failure) cancel?.();
    return intent;
  };
  const timer = setInterval(inspect, 100);
  timer.unref();
  const throwIfStopped = () => {
    if (failure) throw failure;
    if (intent) throw Object.assign(new Error(`stopped by operator: ${intent.actor}: ${intent.reason}`), { reason: "stopped", stop: intent });
  };
  return {
    inspect,
    register(callback) {
      cancel = callback;
      if (intent || failure) callback();
      else inspect();
      return () => { if (cancel === callback) cancel = null; };
    },
    check() {
      inspect();
      throwIfStopped();
    },
    async settle() {
      inspect();
      while (!intent && !failure && failingSince !== null) {
        await pause(retryDelayMs);
        inspect();
      }
      throwIfStopped();
    },
    close() { clearInterval(timer); },
  };
}

// Validate the POSIX helper's final receipt before any group wait.
// Rejects malformed proofs, unknown signal names, out-of-range exit codes,
// impossible code/signal combinations, and helper exit outcomes that disagree
// with the recorded termination state.
export function validatePosixCleanupReceipt(proof, expectedPid, outcome) {
  if (!proof || typeof proof !== "object" || Array.isArray(proof)) {
    throw new Error("POSIX helper outcome or cleanup receipt is unconfirmed");
  }
  const hasTerminationError = Object.hasOwn(proof, "terminationError");
  const validTerminationError = !hasTerminationError || proof.terminationError === "EPERM";
  const hasError = Object.hasOwn(proof, "error");
  const validError = !hasError || (typeof proof.error === "string" && proof.error.length > 0);
  const validSignalName = typeof proof.signal === "string" && Object.hasOwn(osConstants.signals, proof.signal);
  const validNormalCode = Number.isInteger(proof.code) && proof.code >= 0 && proof.code <= 255;
  const validErrorCode = hasError && Number.isInteger(proof.code) && proof.code < 0;
  const validOutcomePair = ((validNormalCode || validErrorCode) && proof.signal === null)
    || (proof.code === null && validSignalName)
    || (proof.code === null && proof.signal === null && (proof.stopped === true || hasError));
  const hasStartTimeTicks = Object.hasOwn(proof, "startTimeTicks");
  const validStartTimeTicks = !hasStartTimeTicks
    || (typeof proof.startTimeTicks === "string" && /^\d+$/u.test(proof.startTimeTicks));
  const validHelperExit = hasTerminationError
    ? outcome?.code === 1 && outcome?.signal === null
    : outcome?.signal === "SIGKILL";
  if (proof.protocol !== posixStopProtocol || proof.pid !== expectedPid || proof.cleanupStarted !== true
    || typeof proof.stopped !== "boolean" || !validTerminationError || !validError
    || !validStartTimeTicks || !validOutcomePair || !validHelperExit) {
    throw new Error("POSIX helper outcome or cleanup receipt is unconfirmed");
  }
  return { hasTerminationError, hasError };
}

function validatePosixGroupExitTimeout(timeoutMs) {
  if (typeof timeoutMs !== "number" || Number.isNaN(timeoutMs) || timeoutMs < 0) {
    throw new RangeError("POSIX group exit timeout must be a non-negative number or Infinity");
  }
  return timeoutMs;
}

export function parseLinuxProcStat(statText) {
  if (typeof statText !== "string") return null;
  const start = statText.indexOf("(");
  const end = statText.lastIndexOf(")");
  if (start <= 0 || end <= start) return null;
  const pid = Number(statText.slice(0, start).trim());
  const fields = statText.slice(end + 1).trim().split(/\s+/u);
  // After ')': 0=state, 1=ppid, 2=pgrp, 3=session, ..., 17=num_threads (20), 19=starttime (22).
  if (fields.length < 20 || fields[0].length !== 1) return null;
  const pgrp = Number(fields[2]);
  const session = Number(fields[3]);
  const numThreads = Number(fields[17]);
  const startTimeRaw = fields[19];
  if (!Number.isInteger(pid) || pid <= 0 || !Number.isInteger(pgrp) || pgrp < 0
      || !Number.isInteger(session) || session < 0
      || !Number.isInteger(numThreads) || numThreads < 0
      || !/^\d+$/u.test(startTimeRaw)) return null;
  return { pid, state: fields[0], pgrp, session, numThreads, startTimeTicks: BigInt(startTimeRaw) };
}

export function linuxProcMountIsUnfiltered(mountInfoText, procRoot = "/proc") {
  if (typeof mountInfoText !== "string") return false;
  const procPrefix = `${procRoot}/`;
  const matches = [];
  for (const line of mountInfoText.split(/\r?\n/u)) {
    if (!line) continue;
    const sep = line.indexOf(" - ");
    if (sep < 0) continue;
    const left = line.slice(0, sep).split(" ");
    const right = line.slice(sep + 3).split(" ");
    if (left.length < 6 || right.length < 3) continue;
    const mountPoint = left[4];
    if (mountPoint === procRoot) {
      matches.push({ fsType: right[0], mountOptions: left[5], superOptions: right[2] });
      continue;
    }
    // A mount over /proc/<pid> or /proc/<pid>/stat can hide a live member.
    if (mountPoint.startsWith(procPrefix) && /^\d+(?:\/|$)/u.test(mountPoint.slice(procPrefix.length))) {
      return false;
    }
  }
  // Stacked mounts resolve by mount hierarchy, not row order; preserve uncertainty.
  if (matches.length !== 1 || matches[0].fsType !== "proc") return false;
  const [matched] = matches;
  const options = [...matched.mountOptions.split(","), ...matched.superOptions.split(",")];
  for (const opt of options) {
    if (!opt.startsWith("hidepid=")) continue;
    const value = opt.slice("hidepid=".length);
    if (value !== "0" && value !== "off") return false;
  }
  return true;
}

export function parseLinuxSelfNsPids(statusText) {
  if (typeof statusText !== "string") return null;
  for (const line of statusText.split(/\r?\n/u)) {
    if (!line.startsWith("NSpid:")) continue;
    const tokens = line.slice("NSpid:".length).trim().split(/\s+/u).filter(Boolean);
    if (tokens.length === 0 || tokens.some((token) => !/^\d+$/u.test(token))) return null;
    const pids = tokens.map(Number);
    if (pids.some((value) => !Number.isInteger(value) || value <= 0)) return null;
    return pids;
  }
  return null;
}

export function inspectLinuxProcessGroup(pgid, { procRoot = "/proc", callerPid = process.pid,
  helperStartTimeTicks, groupToken, readdir = readdirSync, readText = (path) => readFileSync(path, "utf8"),
  readLink = readlinkSync } = {}) {
  if (typeof helperStartTimeTicks !== "bigint" || helperStartTimeTicks < 0n) {
    return { status: "unsupported", reason: "missing-helper-start-time" };
  }
  // Confirm procfs starts at the caller's exact PID namespace (not an ancestor
  // namespace, even when numeric PIDs collide) before comparing PGIDs.
  try {
    if (readLink(`${procRoot}/self`) !== String(callerPid)) {
      return { status: "unsupported", reason: "pid-namespace-mismatch" };
    }
    const nsPids = parseLinuxSelfNsPids(readText(`${procRoot}/self/status`));
    if (!nsPids || nsPids.length !== 1 || nsPids[0] !== callerPid) {
      return { status: "unsupported", reason: "pid-namespace-unverified" };
    }
  } catch (error) {
    if (["EACCES", "EPERM", "ENOENT", "EINVAL"].includes(error?.code)) {
      return { status: "unsupported", reason: "self-status-unavailable" };
    }
    return { status: "unknown" };
  }
  let mountInfo;
  try { mountInfo = readText(`${procRoot}/self/mountinfo`); }
  catch (error) {
    if (["EACCES", "EPERM", "ENOENT", "EINVAL"].includes(error?.code)) {
      return { status: "unsupported", reason: "mountinfo-unavailable" };
    }
    return { status: "unknown" };
  }
  if (!linuxProcMountIsUnfiltered(mountInfo, procRoot)) {
    return { status: "unsupported", reason: "filtered-or-ambiguous-procfs" };
  }
  let entries;
  try { entries = readdir(procRoot); }
  catch (error) {
    if (error?.code === "EACCES" || error?.code === "EPERM") {
      return { status: "unsupported", reason: "procfs-unreadable" };
    }
    return { status: "unknown" };
  }
  let zombies = 0;
  let sawHelperLeader = false;
  const livePids = [];
  for (const entry of entries) {
    if (!/^\d+$/u.test(entry)) continue;
    let raw;
    try { raw = readText(`${procRoot}/${entry}/stat`); }
    catch (error) {
      if (error?.code === "ENOENT" || error?.code === "ESRCH") continue;
      if (error?.code === "EACCES" || error?.code === "EPERM") {
        return { status: "unsupported", reason: "procfs-entry-unreadable" };
      }
      return { status: "unknown" };
    }
    const parsed = parseLinuxProcStat(raw);
    if (!parsed) return { status: "unknown" };
    // Linux cannot reallocate struct pid while any task remains in our old
    // PGID or SID, so a new process holding numeric pid===pgid proves our
    // original group already ceased to exist.
    if (parsed.pid === pgid) {
      if (parsed.startTimeTicks !== helperStartTimeTicks) {
        return { status: "reused", reason: "leader-pid-reused" };
      }
      sawHelperLeader = true;
    }
    if (parsed.pgrp !== pgid) continue;
    // Our detached helper created session===pgid; any member in a different
    // session or older than the helper proves numeric PGID reuse.
    if (parsed.session !== pgid) {
      return { status: "reused", reason: "session-mismatch" };
    }
    if (parsed.startTimeTicks < helperStartTimeTicks) {
      return { status: "reused", reason: "older-start-time" };
    }
    if ((parsed.state === "Z" || parsed.state === "X") && parsed.numThreads === 1) zombies += 1;
    else livePids.push(parsed.pid);
  }
  if (livePids.length > 0) {
    if (sawHelperLeader) return { status: "live" };
    // A leaderless live group could be a replacement group whose new session
    // leader already exited; require positive generation evidence via the
    // inherited group token in /proc/<pid>/environ before remaining unbounded.
    // Members that scrubbed their environment (e.g. env -i / env_clear) or are
    // non-dumpable cannot be anchored this way and fall back to the bounded
    // unconfirmed window.
    if (typeof groupToken !== "string" || groupToken.length === 0 || groupToken.includes("\0")) {
      return { status: "unsupported", reason: "unverified-leaderless-group" };
    }
    const expectedEntry = `ENGRAM_POSIX_GROUP_TOKEN=${groupToken}`;
    let vanished = 0;
    for (const pid of livePids) {
      try {
        const environ = readText(`${procRoot}/${pid}/environ`);
        if (typeof environ === "string" && environ.split("\0").includes(expectedEntry)) {
          return { status: "live" };
        }
      } catch (error) {
        if (error?.code === "ENOENT" || error?.code === "ESRCH") vanished += 1;
      }
    }
    if (vanished === livePids.length) return { status: "unknown" };
    return { status: "unsupported", reason: "unverified-leaderless-group" };
  }
  // Userspace /proc scans cannot atomically prove group quiescence when
  // unreaped zombies remain (a live member could fork and exit between readdir
  // and stat), so preserve the unconfirmed bounded fallback while still
  // accepting ESRCH or reuse proof throughout.
  if (zombies > 0) {
    return { status: "unsupported", reason: "unreaped-zombies-unconfirmed" };
  }
  return { status: "absent" };
}

const linuxWitnessSubprocessScript = `
const [moduleUrl, pgidText, startTicksText, groupToken] = process.argv.slice(1);
try {
  const { inspectLinuxProcessGroup } = await import(moduleUrl);
  const result = inspectLinuxProcessGroup(Number(pgidText), {
    helperStartTimeTicks: /^\\d+$/u.test(startTicksText) ? BigInt(startTicksText) : undefined,
    groupToken: groupToken || undefined,
  });
  if (typeof process.send === "function") process.send(result);
} catch {
  try { if (typeof process.send === "function") process.send({ status: "unknown" }); } catch {}
}
`;

// Run the single Linux /proc witness inside an owned, unreffed subprocess so a
// kernel-blocked /proc read neither stalls stop polling nor blocks launcher
// process exit (unlike Worker threads, which Node joins at teardown).
export function startLinuxProcessGroupWitness(pgid, { helperStartTimeTicks, groupToken, keepAlive = false } = {}) {
  let child;
  try {
    child = spawn(process.execPath, [
      "--input-type=module",
      "-e",
      linuxWitnessSubprocessScript,
      import.meta.url,
      String(pgid),
      typeof helperStartTimeTicks === "bigint" ? String(helperStartTimeTicks) : "",
      typeof groupToken === "string" ? groupToken : "",
    ], { stdio: ["ignore", "ignore", "ignore", "ipc"], windowsHide: true });
  } catch {
    return { promise: Promise.resolve({ status: "unknown" }), release() {} };
  }
  if (!keepAlive) {
    child.channel?.unref?.();
    child.unref();
  }
  let done = false;
  const detach = () => {
    try { if (child.connected) child.disconnect(); } catch { /* already disconnected */ }
    child.channel?.unref?.();
    child.unref();
  };
  const release = () => {
    if (done) return;
    done = true;
    try {
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    } catch { /* already gone */ }
    detach();
  };
  const promise = new Promise((resolve) => {
    child.once("message", (result) => {
      if (done) return;
      done = true;
      detach();
      resolve(result);
    });
    child.once("error", () => {
      if (done) return;
      done = true;
      detach();
      resolve({ status: "unknown" });
    });
    // Use 'close' rather than 'exit' so any buffered IPC message delivered
    // right before process exit is read before falling back to 'unknown'.
    child.once("close", () => {
      if (done) return;
      done = true;
      detach();
      resolve({ status: "unknown" });
    });
  });
  return { promise, release };
}

export function parseDarwinPsRows(output) {
  if (typeof output !== "string") return null;
  const rows = [];
  for (const rawLine of output.split(/\r?\n/u)) {
    const line = rawLine.trim();
    if (!line) continue;
    const match = /^(\d+)\s+(\d+)\s+(\S+)$/u.exec(line);
    if (!match) return null;
    const pid = Number(match[1]);
    const pgid = Number(match[2]);
    const stat = match[3];
    if (!Number.isInteger(pid) || pid < 0 || !Number.isInteger(pgid) || pgid < 0) {
      return null;
    }
    rows.push({ pid, pgid, stat });
  }
  return rows;
}

export function hasOpenRegularLogInLsof(output, pids, logPath) {
  if (typeof output !== "string" || typeof logPath !== "string" || !logPath || logPath.includes("\0")) {
    return { matched: false, seenCount: 0, malformed: true };
  }
  const seen = new Set();
  let currentPid = null;
  let currentFd = null;
  let currentType = null;
  for (const rawLine of output.split(/\r?\n/u)) {
    if (!rawLine) continue;
    const tag = rawLine[0];
    const value = rawLine.slice(1);
    if (tag === "p") {
      if (!/^\d+$/u.test(value)) return { matched: false, seenCount: seen.size, malformed: true };
      const pid = Number(value);
      if (!Number.isInteger(pid) || pid <= 0) return { matched: false, seenCount: seen.size, malformed: true };
      currentPid = pid;
      currentFd = null;
      currentType = null;
      if (pids.has(pid)) seen.add(pid);
    } else if (tag === "f") {
      if (currentPid === null || !value) return { matched: false, seenCount: seen.size, malformed: true };
      currentFd = value;
      currentType = null;
    } else if (tag === "t") {
      if (currentPid === null || currentFd === null || !value) return { matched: false, seenCount: seen.size, malformed: true };
      currentType = value;
    } else if (tag === "n") {
      if (currentPid === null || currentFd === null) return { matched: false, seenCount: seen.size, malformed: true };
      if (pids.has(currentPid) && /^\d+[rwu]?$/u.test(currentFd) && currentType === "REG" && value === logPath) {
        return { matched: true, seenCount: seen.size, malformed: false };
      }
    } else if (currentPid === null || !/^[a-zA-Z]/u.test(tag)) {
      return { matched: false, seenCount: seen.size, malformed: true };
    }
  }
  return { matched: false, seenCount: seen.size, malformed: false };
}

export async function inspectDarwinProcessGroup(pgid, {
  logPath,
  readPsRows,
  readOpenFiles,
} = {}) {
  if (!Number.isInteger(pgid) || pgid <= 0) return { status: "unknown" };
  if (typeof logPath !== "string" || logPath.length === 0 || logPath.includes("\0")) {
    return { status: "unsupported", reason: "missing-log-path" };
  }
  const rowsResult = await readPsRows();
  if (!rowsResult?.ok) {
    if (rowsResult?.code === "ENOENT" || rowsResult?.code === "EACCES") {
      return { status: "unsupported", reason: "ps-unavailable" };
    }
    return { status: "unknown" };
  }
  const rows = parseDarwinPsRows(rowsResult.stdout);
  if (rows === null || rows.length === 0) return { status: "unknown" };
  const members = rows.filter((row) => row.pgid === pgid);
  if (members.length === 0) return { status: "absent" };
  // waitForPosixGroupExit only runs after the original helper (pid === pgid)
  // has been reaped via waitpid. Under POSIX/XNU, a new process can only hold
  // pid === pgid && pgid === pgid after every original group member is gone.
  if (members.some((row) => row.pid === pgid)) {
    return { status: "reused", reason: "leader-pid-reused" };
  }
  const liveMembers = members.filter((row) => !row.stat.startsWith("Z"));
  if (liveMembers.length === 0) {
    return { status: "unsupported", reason: "unreaped-zombies-unconfirmed" };
  }
  const livePidList = liveMembers.map((row) => row.pid);
  const livePidSet = new Set(livePidList);
  const openResult = await readOpenFiles(livePidList);
  if (!openResult?.ok) {
    if (openResult?.code === "ENOENT" || openResult?.code === "EACCES") {
      return { status: "unsupported", reason: "lsof-unavailable" };
    }
    return { status: "unknown" };
  }
  const check = hasOpenRegularLogInLsof(openResult.stdout, livePidSet, logPath);
  if (check.matched) return { status: "live" };
  if (check.malformed || check.seenCount < livePidSet.size) return { status: "unknown" };
  return { status: "unsupported", reason: "unverified-leaderless-group" };
}

function runBoundedWitnessCommand(bin, args, { spawnProcess = spawn, maxBytes = 8 * 1024 * 1024 } = {}) {
  let child;
  try {
    child = spawnProcess(bin, args, {
      env: { LC_ALL: "C", TZ: "UTC", PATH: "/bin:/usr/bin:/usr/sbin" },
      stdio: ["ignore", "pipe", "ignore"],
    });
  } catch (error) {
    return { promise: Promise.resolve({ ok: false, code: error?.code }), cancel() {} };
  }
  child.unref?.();
  let done = false;
  let totalBytes = 0;
  const chunks = [];
  const finishChild = () => {
    try {
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    } catch { /* already gone */ }
    try { child.stdout?.destroy(); } catch { /* ignore */ }
    child.unref?.();
  };
  let resolvePromise = () => {};
  const settle = (value) => {
    if (done) return;
    done = true;
    resolvePromise(value);
  };
  const promise = new Promise((resolve) => {
    resolvePromise = resolve;
    child.stdout?.on("error", () => {});
    child.stdout?.on("data", (chunk) => {
      if (done) return;
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      totalBytes += buf.length;
      if (totalBytes > maxBytes) {
        finishChild();
        settle({ ok: false, reason: "output-limit" });
        return;
      }
      chunks.push(buf);
    });
    child.once("error", (error) => {
      finishChild();
      settle({ ok: false, code: error?.code });
    });
    child.once("close", (code, signal) => {
      if (done) return;
      if (code === 0 && signal === null) {
        settle({ ok: true, stdout: Buffer.concat(chunks).toString("utf8") });
      } else {
        settle({ ok: false, code, signal });
      }
    });
  });
  const cancel = () => {
    if (done) return;
    finishChild();
    settle({ ok: false, reason: "cancelled" });
  };
  return { promise, cancel };
}

export function startDarwinProcessGroupWitness(pgid, {
  logPath,
  spawnProcess = spawn,
  maxBytes = 8 * 1024 * 1024,
} = {}) {
  let released = false;
  let cancelActive = () => {};
  const release = () => {
    released = true;
    cancelActive();
    cancelActive = () => {};
  };
  const runStep = (bin, args) => {
    if (released) return Promise.resolve({ ok: false, reason: "cancelled" });
    const step = runBoundedWitnessCommand(bin, args, { spawnProcess, maxBytes });
    cancelActive = step.cancel;
    return step.promise.finally(() => {
      if (cancelActive === step.cancel) cancelActive = () => {};
    });
  };
  const promise = inspectDarwinProcessGroup(pgid, {
    logPath,
    readPsRows: () => runStep("/bin/ps", ["-A", "-o", "pid=,pgid=,stat="]),
    readOpenFiles: (pids) => runStep("/usr/sbin/lsof", ["-n", "-P", "-F", "pftn", "-p", pids.join(",")]),
  }).then(
    (result) => (released ? { status: "unknown" } : result),
    () => ({ status: "unknown" }),
  );
  return { promise, release };
}

const maxConsecutiveInconclusiveScans = 4;

// Called only after the live child handle has reported helper closure. Never
// send a terminating signal to this numeric group after its leader has exited.
// Confirmation warns once after ten seconds. Where generation-aware group
// identity is available (Linux /proc paired with the helper's start time and
// inherited group token, or Darwin /bin/ps post-reap reuse proof paired with
// structured /usr/sbin/lsof confirmation of the run's private 0600 log fd),
// normal completion waits without a wall-clock cutoff unless an explicit stop
// arrives (applying the shared stop confirmation minute), the witness reports
// `unsupported` (including unreaped zombies or unverified leaderless members,
// applying the shared confirmation minute from that observation while still
// accepting ESRCH or reuse proof throughout), an off-loop witness scan stalls,
// or consecutive inconclusive (`unknown`/`absent`) scans persist past the
// transient retry budget. Proof of numeric PID/PGID reuse (`reused`) confirms
// original group disappearance. Where group identity cannot be established,
// confirmation keeps the bounded unconfirmed fallback.
export async function waitForPosixGroupExit(pgid, { probe,
  timeoutMs = operationMinimumMs, stopTimeoutMs = operationMinimumMs, control, inspectGroup,
  helperStartTimeTicks, groupToken, logPath, inspectIntervalMs = 250, now = () => performance.now(), sleep = pause } = {}) {
  validatePosixGroupExitTimeout(timeoutMs);
  validatePosixGroupExitTimeout(stopTimeoutMs);
  if (typeof inspectIntervalMs !== "number" || !Number.isFinite(inspectIntervalMs) || inspectIntervalMs < 0) {
    throw new RangeError("POSIX group witness interval must be a non-negative finite number");
  }
  const usingDefaultProbe = probe === undefined;
  const probeGroup = usingDefaultProbe ? ((pid) => process.kill(-pid, 0)) : probe;
  const groupWitness = inspectGroup !== undefined
    ? inspectGroup
    : (usingDefaultProbe && process.platform === "linux"
      ? (pid) => startLinuxProcessGroupWitness(pid, { helperStartTimeTicks, groupToken })
      : (usingDefaultProbe && process.platform === "darwin"
        ? (pid) => startDarwinProcessGroupWitness(pid, { logPath })
        : null));
  const started = now();
  let deadline = started + timeoutMs;
  let witnessDeadline = Number.POSITIVE_INFINITY;
  let warned = false;
  let inconclusiveScans = 0;
  let unsupportedReason = null;
  let lastInspectedAt = null;
  let scanInFlight = null;
  let scanStartedAt = null;
  let releaseInFlightScan = () => {};
  let pendingInspection = null;
  let settled = false;
  let unregister = () => {};
  const warnOnce = () => {
    const waited = now() - started;
    // Inside an operation that is named already, such as a preflight command,
    // that operation's warning covers this wait.
    if (warned || waited < warnAfterMs || insideOperation()) return;
    warned = true;
    try { warningSink.write(`warning: process group cleanup confirmation is still running after 10 seconds; attempt=${nextAttempt()}; elapsed_ms=${Math.round(waited)}\n`); }
    catch { /* observation never fails the confirmation */ }
  };
  const applyInspection = (inspection) => {
    if (unsupportedReason === "witness-stalled") {
      unsupportedReason = null;
      witnessDeadline = Number.POSITIVE_INFINITY;
    }
    if (inspection?.status === "reused") {
      warnOnce();
      return true;
    }
    if (inspection?.status === "live") {
      // Positive generation identity clears any transient witness fallback
      // without lifting an explicit timeout or stop deadline.
      inconclusiveScans = 0;
      witnessDeadline = Number.POSITIVE_INFINITY;
      unsupportedReason = null;
    } else if (inspection?.status === "unsupported") {
      inconclusiveScans = 0;
      unsupportedReason = inspection.reason ?? "witness-unsupported";
      if (!Number.isFinite(witnessDeadline)) {
        witnessDeadline = now() + stopTimeoutMs;
      }
    } else {
      inconclusiveScans += 1;
      if (inconclusiveScans >= maxConsecutiveInconclusiveScans) {
        unsupportedReason ??= "witness-inconclusive";
        if (!Number.isFinite(witnessDeadline)) {
          witnessDeadline = now() + stopTimeoutMs;
        }
      }
    }
    return false;
  };
  if (control && !Number.isFinite(timeoutMs)) {
    unregister = control.register(() => {
      deadline = Math.min(deadline, now() + stopTimeoutMs);
    });
  }
  try {
    while (true) {
      try {
        probeGroup(pgid);
      } catch (error) {
        if (error.code === "ESRCH") { warnOnce(); return; }
        if (error.code !== "EPERM") { warnOnce(); throw error; }
      }
      if (groupWitness) {
        if (pendingInspection !== null) {
          const completed = pendingInspection;
          pendingInspection = null;
          if (applyInspection(completed)) return;
        }
        const current = now();
        if (scanInFlight !== null) {
          // Bound an off-loop scan that stalls in the kernel (e.g. D-state
          // /proc/<pid>/environ read) so stop polling and deadlines still run.
          if (!Number.isFinite(witnessDeadline)
              && current - scanStartedAt >= Math.min(stopTimeoutMs, Math.max(inspectIntervalMs, 250))) {
            unsupportedReason ??= "witness-stalled";
            witnessDeadline = scanStartedAt + stopTimeoutMs;
          }
        } else if (lastInspectedAt === null || current - lastInspectedAt >= inspectIntervalMs) {
          const rawResult = groupWitness(pgid);
          const scanPromise = typeof rawResult?.then === "function"
            ? rawResult
            : (typeof rawResult?.promise?.then === "function" ? rawResult.promise : null);
          if (scanPromise !== null) {
            const token = {};
            const release = typeof rawResult?.release === "function" ? rawResult.release : () => {};
            scanInFlight = token;
            scanStartedAt = current;
            releaseInFlightScan = release;
            scanPromise.then(
              (inspection) => {
                if (!settled && scanInFlight === token) {
                  pendingInspection = inspection;
                  scanInFlight = null;
                  scanStartedAt = null;
                  releaseInFlightScan = () => {};
                  lastInspectedAt = now();
                }
              },
              () => {
                if (!settled && scanInFlight === token) {
                  pendingInspection = { status: "unknown" };
                  scanInFlight = null;
                  scanStartedAt = null;
                  releaseInFlightScan = () => {};
                  lastInspectedAt = now();
                }
              },
            );
          } else {
            lastInspectedAt = current;
            if (applyInspection(rawResult)) return;
          }
        }
      } else {
        inconclusiveScans = 0;
      }
      warnOnce();
      const effectiveDeadline = Math.min(deadline, witnessDeadline);
      if (now() >= effectiveDeadline) {
        const witnessExpired = witnessDeadline <= deadline && unsupportedReason !== null;
        throw new Error(witnessExpired
          ? `owned POSIX process group disappearance is unconfirmed (POSIX group witness unsupported: ${unsupportedReason})`
          : "owned POSIX process group disappearance is unconfirmed");
      }
      const remaining = Number.isFinite(effectiveDeadline) ? Math.max(0, effectiveDeadline - now()) : 25;
      await sleep(Math.min(25, remaining));
    }
  } finally {
    settled = true;
    try { releaseInFlightScan(); } catch { /* best-effort witness handle release */ }
    releaseInFlightScan = () => {};
    unregister();
  }
}

export function posixGroupExitOptions({
  stopped = false,
  proof,
  groupExitTimeoutMs,
  groupExitStopTimeoutMs,
  groupProbe,
  control,
  platform = process.platform,
  inspectGroup,
  groupToken,
  logPath,
} = {}) {
  const boundedByState = stopped || proof?.stopped === true || Boolean(proof?.terminationError);
  const helperStartTimeTicks = typeof proof?.startTimeTicks === "string" && /^\d+$/u.test(proof.startTimeTicks)
    ? BigInt(proof.startTimeTicks)
    : undefined;
  const hasGroupToken = typeof groupToken === "string" && groupToken.length > 0 && !groupToken.includes("\0");
  const hasLogPath = typeof logPath === "string" && logPath.length > 0 && !logPath.includes("\0");
  const hasIdentityWitness = inspectGroup !== undefined
    ? Boolean(inspectGroup)
    : (groupProbe === undefined && (
      (platform === "linux" && helperStartTimeTicks !== undefined && hasGroupToken)
      || (platform === "darwin" && hasLogPath)
    ));
  const timeoutMs = groupExitTimeoutMs !== undefined
    ? validatePosixGroupExitTimeout(groupExitTimeoutMs)
    : ((boundedByState || !hasIdentityWitness) ? operationMinimumMs : Number.POSITIVE_INFINITY);
  // An explicit Infinity override (used by integration test fixtures so host
  // teardown latency never flakes a test) also disables the 60s stop/witness
  // cutoff unless groupExitStopTimeoutMs is explicitly supplied; production
  // callers leave groupExitTimeoutMs undefined and retain the 60s bounds.
  const stopTimeoutMs = groupExitStopTimeoutMs !== undefined
    ? validatePosixGroupExitTimeout(groupExitStopTimeoutMs)
    : (groupExitTimeoutMs === Number.POSITIVE_INFINITY ? Number.POSITIVE_INFINITY : undefined);
  return {
    timeoutMs,
    ...(stopTimeoutMs !== undefined ? { stopTimeoutMs } : {}),
    ...(helperStartTimeTicks !== undefined ? { helperStartTimeTicks } : {}),
    ...(!Number.isFinite(timeoutMs) && control ? { control } : {}),
    ...(groupProbe === undefined ? {} : { probe: groupProbe }),
    ...(inspectGroup === undefined ? {} : { inspectGroup }),
    ...(hasGroupToken ? { groupToken } : {}),
    ...(hasLogPath ? { logPath } : {}),
  };
}

export async function runPosixCommand(command, args, { cwd, env, log, runDir, control, groupExitTimeoutMs, groupExitStopTimeoutMs, helperCloseTimeoutMs, groupProbe }) {
  if (!["darwin", "linux"].includes(process.platform)) throw refused("POSIX process groups are unavailable on this platform");
  control.check();
  const groupToken = randomUUID();
  const helperEnv = { ...(env ?? process.env), ENGRAM_POSIX_GROUP_TOKEN: groupToken };
  const receipt = join(runDir, `group-${randomUUID()}.json`);
  const helper = fileURLToPath(new URL("./launcher-process-group.mjs", import.meta.url));
  const { fd, logPath } = warnWhileBlocking("command log creation", () => {
    const fd = openSync(log, "wx", 0o600);
    let logPath;
    if (process.platform === "darwin") {
      try { logPath = realpathSync.native(log); } catch { logPath = undefined; }
    }
    return { fd, logPath };
  });
  let unregister = () => {}, child, admitted = false, stopped = false, helperExited = false, deadline, closing = () => {};
  // From the spawn to the helper's ready message: a cold start past ten
  // seconds is named. Settled on readiness, error or exit.
  const starting = warnWhileRunning("POSIX helper startup");
  try {
    const outcome = await new Promise((done, reject) => {
      // Inside an operation the parent already names, such as a preflight probe,
      // the helper names nothing itself.
      const spec = Buffer.from(JSON.stringify({ command, args, cwd, receipt, ownedByParent: insideOperation() })).toString("base64");
      child = spawn(process.execPath, [helper, spec], { cwd, env: helperEnv, detached: true,
        stdio: ["ignore", fd, fd, "ipc"] });
      const send = (message) => {
        if (child.connected) child.send(message, () => {});
      };
      // The stop arrives from a poll outside this call's operation, so whether
      // an enclosing operation already names the wait is taken here.
      const owned = insideOperation();
      unregister = control.register(() => {
        if (stopped) return;
        stopped = true;
        if (helperExited) return;
        send({ kind: "stop" });
        // The shared minute for the helper's own cleanup, plus its one-second
        // TERM-to-KILL step.
        closing = owned ? () => false : warnWhileRunning("POSIX helper closure after stop");
        const closeTimeoutMs = helperCloseTimeoutMs ?? (operationMinimumMs + 1_000);
        if (Number.isFinite(closeTimeoutMs)) {
          deadline = setTimeout(() => {
            closing();
            child.unref();
            if (child.connected) child.disconnect();
            reject(Object.assign(new Error("POSIX helper closure is unconfirmed"), { cleanupUnconfirmed: true }));
          }, closeTimeoutMs);
        }
      });
      child.once("message", (message) => {
        starting();
        if (message?.ready !== true) { reject(new Error("invalid POSIX helper startup response")); return; }
        if (stopped) send({ kind: "stop" });
        else { admitted = true; send({ kind: "start" }); }
      });
      child.once("error", (error) => { starting(); reject(error); });
      // Reap the helper independently of IPC EOF: escaped descendants must
      // not keep a completed command waiting for inherited descriptors.
      child.once("exit", (code, signal) => {
        helperExited = true;
        starting();
        clearTimeout(deadline);
        closing();
        child.channel?.unref();
        if (child.connected) child.disconnect();
        done({ code, signal });
      });
    });
    // Release the helper-phase cancellation slot before post-exit group
    // confirmation so an arriving stop can bound an unbounded normal wait.
    unregister();
    unregister = () => {};
    // Validate the already-final helper receipt before any group wait: a
    // missing or invalid receipt already makes cleanup unconfirmed.
    const proof = read(receipt);
    validatePosixCleanupReceipt(proof, child.pid, outcome);
    // Closure/reaping precedes every group probe. Signal zero only observes;
    // EPERM must eventually become ESRCH, never merely be treated as success.
    await waitForPosixGroupExit(
      child.pid,
      posixGroupExitOptions({ stopped, proof, groupExitTimeoutMs, groupExitStopTimeoutMs, groupProbe, control, groupToken, logPath }),
    );
    const unsolicited = proof.stopped === true && !stopped;
    return { code: unsolicited ? 1 : proof.code, signal: proof.signal,
      ...(unsolicited ? { error: "POSIX helper stopped without a controller request" }
        : proof.error ? { error: proof.error } : {}),
      cleanup: { method: posixStopProtocol, scope: "process-group", confirmed: true, activeProcesses: 0, receipt },
      stopped: proof.stopped === true };
  } catch (error) {
    // Closing our private channel asks the living helper to clean its own
    // group. No recovered numeric PID is ever used as a fallback killer.
    if (child) { child.unref(); if (child.connected) child.disconnect(); }
    if (admitted || error.cleanupUnconfirmed) throw Object.assign(error, { cleanupUnconfirmed: true });
    throw Object.assign(error, { reason: "helper-start-failed" });
  } finally { starting(); clearTimeout(deadline); closing(); unregister(); closeSync(fd); }
}

// Walk each component before creating the next one. A pre-existing junction
// must be refused before recursive mkdir or the compiler can follow it.
// Its callers name the preparation or inspection it belongs to.
function checkScratchAncestors(cwd, scratch, create, directory = "launcher-jobs") {
  const root = realpathSync(cwd);
  let current = root;
  for (const name of ["target", "tmp", directory, basename(scratch)]) {
    const path = join(current, name);
    let entry;
    try { entry = lstatSync(path); }
    catch (error) {
      if (!create || error.code !== "ENOENT") throw error;
      // Another launcher or Cargo may have created this component since lstat.
      // Inspect that entry below just as strictly as one we created ourselves.
      try { mkdirSync(path); }
      catch (creationError) { if (creationError.code !== "EEXIST") throw creationError; }
      entry = lstatSync(path);
    }
    if (entry.isSymbolicLink() || !entry.isDirectory()) throw new Error(`compiler scratch ancestor is a link or not a directory: ${path}`);
    const actual = realpathSync(path);
    if (actual.toLowerCase() !== path.toLowerCase() || !actual.toLowerCase().startsWith(`${root.toLowerCase()}\\`)) {
      throw new Error("compiler scratch path escaped worktree");
    }
    current = path;
  }
  if (current.toLowerCase() !== scratch.toLowerCase()) throw new Error("compiler scratch root is not canonical");
}

// PowerShell can write its module cache before the workload starts. Pin it
// before spawning either the identity query or the job supervisor, without
// changing the caller's AppData, profile, or process environment.
export function powerShellEnvironment(cwd, key, env) {
  const childEnv = { ...env };
  if (process.platform !== "win32") return childEnv;
  if (!/^[a-z0-9][a-z0-9-]*$/u.test(key)) throw new Error("invalid PowerShell scratch key");
  // One preparation: resolving the root, creating and checking the scratch
  // path and checking the cache, named once if together they pass ten seconds.
  const cache = namedIfSlow("PowerShell scratch preparation", () => {
    const scratch = join(realpathSync(cwd), "target", "tmp", "launcher-powershell", key);
    checkScratchAncestors(cwd, scratch, true, "launcher-powershell");
    checkScratchAncestors(cwd, scratch, false, "launcher-powershell");
    const cache = join(scratch, "ModuleAnalysisCache");
    try {
      const entry = lstatSync(cache);
      if (entry.isSymbolicLink() || !entry.isFile()) throw new Error("PowerShell cache must be a regular file");
    } catch (error) { if (error.code !== "ENOENT") throw error; }
    return cache;
  });
  for (const name of Object.keys(childEnv)) if (name.toUpperCase() === "PSMODULEANALYSISCACHEPATH") delete childEnv[name];
  childEnv.PSModuleAnalysisCachePath = cache;
  return childEnv;
}

// No raw taskkill, parent-PID snapshots or recovered IDs. The living supervisor
// owns a kernel job handle from before the first workload instruction.
export async function runJobCommand(command, args, { cwd, env, log, runDir, control, powerShell }) {
  if (process.platform !== "win32") throw refused("Windows job containment is unavailable on this platform");
  control.check();
  const receipt = join(runDir, `job-${randomUUID()}.json`);
  const scratch = resolve(cwd, "target", "tmp", "launcher-jobs", randomUUID());
  const helper = fileURLToPath(new URL("./launcher-process-job.ps1", import.meta.url));
  const source = fileURLToPath(new URL("./launcher-process-job.cs", import.meta.url));
  // Fixed code only. Paths and payload are data in the helper environment, not
  // interpolated shell text; inline commands also work under Restricted/AllSigned.
  const bootstrap = "& ([ScriptBlock]::Create([IO.File]::ReadAllText($env:ENGRAM_LAUNCHER_JOB_HELPER))) -Spec $env:ENGRAM_LAUNCHER_JOB_SPEC";
  let fd;
  let supervisorStarted = false;
  let unregister = () => {};
  try {
    const childEnv = powerShellEnvironment(cwd, basename(runDir), env);
    const spec = Buffer.from(JSON.stringify({ command, args, cwd, receipt, source, ownedByParent: insideOperation(),
      environment: Object.entries(childEnv).filter(([, value]) => value !== undefined).map(([name, value]) => `${name}=${value}`) })).toString("base64");
    const helperEnv = Object.fromEntries(Object.entries(childEnv).filter(([name]) => !["TEMP", "TMP"].includes(name.toUpperCase())));
    // Creating the scratch path and verifying it before helper startup is one
    // preparation, named once if it passes ten seconds.
    namedIfSlow("compiler scratch preparation", () => {
      checkScratchAncestors(cwd, scratch, true);
      checkScratchAncestors(cwd, scratch, false);
    });
    fd = namedIfSlow("command log creation", () => openSync(log, "wx", 0o600));
    const outcome = await new Promise((done, reject) => {
      // Creating the supervisor process is synchronous and can block on a cold load.
      // The helper times its own startup from this spawn on the Windows
      // performance counter, which Node's high-resolution time also reads.
      const child = namedIfSlow("command start", () => spawn(powerShell, ["-NoProfile", "-NonInteractive", "-Command", bootstrap],
        { cwd, env: { ...helperEnv, TEMP: scratch, TMP: scratch,
          ENGRAM_LAUNCHER_JOB_HELPER: helper, ENGRAM_LAUNCHER_JOB_SPEC: spec,
          ENGRAM_LAUNCHER_JOB_STARTED_NS: process.hrtime.bigint().toString() }, windowsHide: true, stdio: ["pipe", fd, fd] }));
      // After a stop request, the wait for the supervisor to clean up and close
      // is named once after ten seconds, as the POSIX path names its own.
      let closing = () => {};
      supervisorStarted = Boolean(child.pid);
      child.on("spawn", () => { supervisorStarted = true; });
      child.on("error", reject);
      child.on("close", (code, signal) => { closing(); done({ code, signal }); });
      let sent = false;
      child.stdin?.on("error", () => {}); // A naturally ended supervisor can close first.
      // The stop arrives from a poll outside this call's operation, so whether
      // an enclosing operation already names the wait is taken here.
      const owned = insideOperation();
      unregister = control.register(() => {
        if (sent) return;
        sent = true;
        closing = owned ? () => false : warnWhileRunning("job helper closure after stop");
        child.stdin?.end("stop\n");
      });
    });
    const proof = read(receipt);
    if (proof.Phase === "helper" && proof.CleanupConfirmed === true && proof.ActiveProcesses === 0) {
      throw Object.assign(new Error(proof.Error ?? "job helper could not start"),
        { reason: "helper-start-failed", helperStartupFailure: true });
    }
    const peakCommitByte = (value) => Number.isSafeInteger(value) && value >= 0 ? value : null;
    const peakJobCommitBytes = peakCommitByte(proof.PeakJobCommitBytes);
    const peakProcessCommitBytes = peakCommitByte(proof.PeakProcessCommitBytes);
    const memory = peakJobCommitBytes !== null || peakProcessCommitBytes !== null
      ? { peakJobCommitBytes, peakProcessCommitBytes } : undefined;
    const matchingExit = Number.isInteger(proof.ExitCode) && !outcome.signal
      && Number.isInteger(outcome.code) && (outcome.code >>> 0) === (proof.ExitCode >>> 0);
    if (proof.CleanupConfirmed !== true || proof.ActiveProcesses !== 0 || !matchingExit) {
      // The helper uses UINT32_MAX when it cannot observe membership.
      const active = proof.ActiveProcesses;
      const activeProcesses = matchingExit && proof.Phase === "workload" && proof.CleanupConfirmed === false
        && Number.isInteger(active) && active > 0 && active < 0xffffffff ? active : null;
      const workloadMemory = matchingExit && proof.Phase === "workload" ? memory : undefined;
      throw Object.assign(new Error(`job cleanup or exit receipt is unconfirmed: ${receipt}`),
        { activeProcesses, ...(workloadMemory ? { memory: workloadMemory } : {}) });
    }
    return { code: proof.ExitCode >>> 0, signal: null, ...(proof.Error ? { error: proof.Error } : {}),
      ...(memory ? { memory } : {}),
      cleanup: { method: stopProtocol, confirmed: true, activeProcesses: 0, receipt }, stopped: proof.Stopped === true };
  } catch (error) {
    if (error.reason === "stopped") throw error;
    // Missing proof after supervisor startup is uncertainty. A missing disk
    // marker is never evidence that the supervisor did not launch a workload.
    if (supervisorStarted && !error.helperStartupFailure) throw Object.assign(error, {
      cleanupUnconfirmed: true,
      cleanup: { method: stopProtocol, confirmed: false, activeProcesses: error.activeProcesses ?? null, receipt },
      ...(error.memory ? { memory: error.memory } : {}),
    });
    throw Object.assign(error, { reason: "helper-start-failed" });
  } finally {
    unregister();
    if (fd !== undefined) closeSync(fd);
    try {
      const present = namedIfSlow("compiler scratch inspection", () => {
        if (!existsSync(scratch)) return false;
        checkScratchAncestors(cwd, scratch, false);
        const inspect = (path) => {
          if (lstatSync(path).isSymbolicLink()) throw new Error("compiler scratch contains a link");
          if (lstatSync(path).isDirectory()) for (const name of readdirSync(path)) inspect(join(path, name));
        };
        inspect(scratch);
        return true;
      });
      if (present) {
        await removeWithRetry(scratch, { recursive: true, force: true, operation: "compiler scratch cleanup" });
      }
    } catch (error) {
      // The workload is already settled. Retaining compiler scratch is a
      // diagnostic, never a replacement for its outcome or cleanup proof.
      try { namedIfSlow("command log append", () => appendFileSync(log, `\ncompiler scratch retained: ${error.message}\n`)); } catch { /* log may itself be unavailable */ }
    }
  }
}

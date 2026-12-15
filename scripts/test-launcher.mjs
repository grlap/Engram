#!/usr/bin/env node
// One execution, durable logs, one completion. Notification retries never run tests.
import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { constants, accessSync, closeSync, createReadStream, existsSync, linkSync, lstatSync, mkdirSync,
  openSync, readFileSync, readlinkSync, realpathSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { availableParallelism, hostname } from "node:os";
import { basename, delimiter, dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { inspect } from "node:util";
import { captureCommitInputStatus, compareSourceIds, isolatedGitEnvironment, sourceBinaryPath, sourceIdDifference, sourceIdsEqual, sourceIdLimitations } from "./launcher-source-id.mjs";
import { posixStopProtocol, powerShellEnvironment, requestStop, runJobCommand, runPosixCommand, stopController, stopProtocol, withStopLock } from "./launcher-stop.mjs";
import { directChildrenOfPid as queryDirectChildrenOfPid, formatWindowsSupervisorInspection, inspectWindowsSupervisor as inspectWindowsSupervisorRun } from "./launcher-windows-supervisor.mjs";
import { asOneOperation, endWithinWarningBound, namedIfSlow, nextAttempt, operationMinimumMs, warnAfterMs, warningSink, warnWhileBlocking, warnWhileRunning } from "./operation-warning.mjs";
import { registerTestRun, confirmDetachedRegistration, registerOwnRunWait, ownRunWaitLine, registrationConfirmed, registrationLine,
  validateRequestMessageSelection } from "./test-run-registration.mjs";

const script = fileURLToPath(import.meta.url);
const repository = resolve(dirname(script), "..");
const diagnosticLimit = 2400;
const inspectionLimit = 6000;
const usageFailure = (message) => Object.assign(new Error(message), { safeCompletionText: message });
const quote = (value) => JSON.stringify(value).replace(/[\u0085\u2028\u2029]/gu,
  (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);

function launchText(value, name, maxBytes, address = false) {
  if (typeof value !== "string" || !value.trim() || /[\r\n]/u.test(value)
    || Buffer.byteLength(value) > maxBytes || (address && (value !== value.trim() || value.startsWith("-")))) {
    throw usageFailure(`${name} requires nonblank single-paragraph text of at most ${maxBytes} UTF-8 bytes${address ? "; session addresses have no outer whitespace and cannot start with -" : ""}`);
  }
}

function validateLaunchMetadata({ item, nextTransition }) {
  if (item !== undefined) launchText(item, "--item", 256);
  if (nextTransition !== undefined) {
    if (!nextTransition || typeof nextTransition !== "object" || Array.isArray(nextTransition)
      || Object.keys(nextTransition).some((key) => !["owner", "action"].includes(key))) {
      throw new Error("nextTransition requires only owner and action");
    }
    launchText(nextTransition.owner, "--next-owner", 256, true);
    launchText(nextTransition.action, "--next-action", 2000);
  }
}

// Saved once before admission, for every completion projection. The execution
// request remains separate; stages may rewrite it without changing this intent.
function publishCompletionRequest(runDir, request) {
  const { runId, root, owner, started, sourceId, item, nextTransition, notifyTo, registration, detached } = request;
  save(join(runDir, "completion.request.json"), {
    runId, root, owner, started, sourceId, item, nextTransition, notifyTo, registration, detached,
    ...(request.sourceBinary ? { sourceBinary: request.sourceBinary } : {}),
    ...(request.input !== undefined ? { input: request.input, commit: request.commit, tree: request.tree } : {}),
    ...(request.requestMessageId !== undefined ? { requestMessageId: request.requestMessageId, full: request.full } : {}),
  });
}
function publishLaunchRequest(runDir, request) {
  // Only createRun writes these files, before an executor or notifier can run.
  // Complete rename publication works on filesystems without hard links.
  save(join(runDir, "request.json"), request);
  publishCompletionRequest(runDir, request);
  if (request.notifyTo) save(join(runDir, "notification.target.json"), {
    runId: request.runId, root: request.root, owner: request.owner, notifyTo: request.notifyTo,
    ...(request.nextTransition && request.nextTransition.owner !== request.notifyTo
      && request.nextTransition.owner !== request.owner ? { nextOwner: request.nextTransition.owner } : {}),
  });
}
function completionRequest(runDir) {
  const snapshot = join(runDir, "completion.request.json");
  // Historical completion projection can read a pre-snapshot request. New
  // execution admission separately requires the immutable admitted snapshot.
  // A damaged snapshot never falls back to the mutable execution request.
  return readJson(exists(snapshot) ? snapshot : join(runDir, "request.json"));
}

// Publish complete immutable retry material, including under concurrent sends.
function publish(path, text) {
  const temporary = `${path}.${randomUUID()}.tmp`;
  namedIfSlow("run record publication", () => {
    try {
      writeFileSync(temporary, text, { flag: "wx", mode: 0o600 });
      try { linkSync(temporary, path); }
      catch (error) { if (error.code !== "EEXIST") throw error; }
    } finally { rmSync(temporary, { force: true }); }
  });
}
// A run without terminal results is alive while its heartbeat is fresh: the
// launcher refreshes `heartbeat.at` every `heartbeat.everyMs`, and a heartbeat
// older than this many intervals means the launcher has most likely stopped,
// whatever process now holds its pid. The window is never shorter than the
// shared minute plus two beats, so a launcher blocked for up to a minute with
// no beat, as in an identity query, still reads as running; an unusually slow
// input capture can briefly read as interrupted until the next beat.
export const HEARTBEAT_STALE_INTERVALS = 3;
export const heartbeatStaleAfterMs = (everyMs) =>
  Math.max(HEARTBEAT_STALE_INTERVALS * everyMs, operationMinimumMs + 2 * everyMs);
const validHeartbeatEveryMs = (value) => Number.isInteger(value) && value >= 1_000 && value <= 600_000;
function heartbeatEveryMs(env) {
  const raw = env.ENGRAM_LAUNCHER_HEARTBEAT_MS;
  if (raw === undefined || raw === "") return 10_000;
  const value = Number(raw);
  if (!validHeartbeatEveryMs(value)) {
    throw usageFailure("ENGRAM_LAUNCHER_HEARTBEAT_MS must be an integer from 1000 to 600000");
  }
  return value;
}

// Refreshes only the heartbeat of the record already saved at `path`, never
// a terminal one, so a reader sees a live run without provisional fields.
function startSavedHeartbeat(path, everyMs) {
  if (!validHeartbeatEveryMs(everyMs)) return undefined;
  const timer = setInterval(() => {
    try {
      const saved = readJson(path);
      if (isTerminal(saved) || !saved.heartbeat) return;
      saved.heartbeat.at = new Date().toISOString();
      save(path, saved, { renameWindowMs: beatRenameWindowMs });
    } catch { /* retried on the next beat */ }
  }, everyMs);
  timer.unref();
  return timer;
}

// A reader holding results.json open can make one save fail on Windows;
// the next beat retries, and a missed beat never fails the run.
function startHeartbeat(path, result, everyMs) {
  const timer = setInterval(() => {
    result.heartbeat.at = new Date().toISOString();
    try { save(path, result, { renameWindowMs: beatRenameWindowMs }); } catch { /* retried on the next beat */ }
  }, everyMs);
  timer.unref();
  return timer;
}
// Run records are small local files; a read or probe that returns after ten
// seconds is named as it returns.
const readJson = (path) => namedIfSlow("run record read", () => JSON.parse(readFileSync(path, "utf8")));
const exists = (path) => namedIfSlow("run record lookup", () => existsSync(path));
function readResults(runDir) {
  try { return readJson(join(runDir, "results.json")); }
  catch (error) {
    throw Object.assign(usageFailure("results-unreadable"), { runDir, cause: error });
  }
}
const transientRenameCodes = new Set(["EPERM", "EACCES", "EBUSY"]);
// Windows can refuse a rename for a moment while another process, such as an
// indexer or antivirus scanner, holds the target open. Retry that I/O for up
// to the shared minute, with one warning after ten seconds, so a transient
// refusal cannot cost a run its terminal result; this never reruns a test.
// One warning for one save, however its steps end: `warning` is shared by the
// write, the rename retries and the cleanup of a single save. A save keeps
// this thread until it ends, so its line goes at once to a writer thread
// rather than queued behind a retry loop that would hold it until the loop
// ended; the save never waits for stderr.
function saveWarning(to, warning, waited) {
  if (warning.warned || waited < warnAfterMs) return;
  warning.warned = true;
  try { warningSink.write(`warning: saving ${basename(to)} is still running after 10 seconds; attempt=${nextAttempt()}; elapsed_ms=${Math.round(waited)}\n`); }
  catch { /* observation never fails the save */ }
}
// `saveStarted` is when the whole save began, for its warning; the retry
// window still starts at the rename, so the write never shortens it.
export function renameWithRetry(from, to, { rename = renameSync, windowMs = operationMinimumMs, delayMs = 25,
  now = () => performance.now(), saveStarted, warning = { warned: false } } = {}) {
  const started = now();
  const warnFrom = saveStarted ?? started;
  // Checked whenever the time is read, on a refusal, a success or the end of
  // the window, so a save that took ten seconds or more is named once.
  // One clock read per check serves both the warning and the window.
  const warnAt = (at) => saveWarning(to, warning, at - warnFrom);
  while (true) {
    try { rename(from, to); }
    catch (error) {
      const at = now();
      warnAt(at);
      // A permanent refusal, first or after transient ones, ends the save.
      if (!transientRenameCodes.has(error.code)) throw error;
      if (at - started >= windowMs) throw error;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, delayMs);
      continue;
    }
    // A first rename that itself took ten seconds is named too.
    warnAt(now());
    return;
  }
}
// The host reads each run artifact through the same one-MiB file bound.
// This is a transport bound, independent of the owner's observation bound.
const runJsonBytes = 1024 * 1024;
export function encodeRunRecord(value, name = "run JSON") {
  const text = `${JSON.stringify(value)}\n`;
  if (Buffer.byteLength(text, "utf8") > runJsonBytes) {
    const message = `${name} exceeds the one-MiB run artifact bound (output_limit)`;
    throw Object.assign(new Error(message), { reason: "input-unverified",
      refusal: { code: "output_limit", message }, artifactLimit: true });
  }
  return text;
}
// A beat, which the next beat repeats, tries its rename only briefly: it must
// not hold the launcher's thread. Every other save waits out the minute.
const beatRenameWindowMs = 500;
export function save(path, value, { renameWindowMs = operationMinimumMs, write = writeFileSync, remove = rmSync,
  rename = renameSync, now = () => performance.now() } = {}) {
  const name = basename(path);
  const text = encodeRunRecord(value, name);
  // Before every stage, leave room for a complete matching S1 and the
  // terminal refusal metadata. Later stage facts are checked again as saved.
  if (name === "results.json" && value.state === "running" && value.sourceIdBefore
      && !Object.hasOwn(value, "sourceIdAfter")) {
    encodeRunRecord({ ...value, sourceIdAfter: value.sourceIdBefore,
      ended: new Date().toISOString(), state: "failed", exitCode: 1,
      reason: "input-unverified", error: "results.json exceeds the one-MiB run artifact bound (output_limit)" }, name);
  }
  const temporary = `${path}.${randomUUID()}.tmp`;
  // The whole save is one operation for its warning: the temporary write,
  // the rename with its retries, and the cleanup.
  const saveStarted = now(), warning = { warned: false };
  const check = () => saveWarning(path, warning, now() - saveStarted);
  // Checked as each step ends, whether it returns or throws: a slow write is
  // named before the rename starts, and a failing cleanup still names the save.
  try {
    try { write(temporary, text, { flag: "wx", mode: 0o600 }); } finally { check(); }
    renameWithRetry(temporary, path, { windowMs: renameWindowMs, rename, now, saveStarted, warning });
  } finally {
    try { remove(temporary, { force: true }); } finally { check(); }
  }
}

function unavailableResultInput(result, error) {
  Object.assign(result, { state: "failed", exitCode: 1, reason: "input-unverified",
    error: error.message, sourceIdAfter: null });
  if (result.input?.kind === "commit") {
    Object.assign(result.input, { eligible: false, unavailableReason: error.message });
    delete result.input.after;
    delete result.input.outcome;
  }
  // Keep S0 when it fits. Otherwise the complete observation is unavailable
  // in this record; never keep only some paths or silently drop stage facts.
  try { encodeRunRecord(result, "results.json"); }
  catch (failure) {
    if (!failure.artifactLimit) throw failure;
    result.sourceIdBefore = null;
  }
}

function boundedRunError(message, runDir) {
  if (message.length <= diagnosticLimit) return message;
  const name = `worker-error-${randomUUID()}.log`;
  const diagnosticPath = join(runDir, name);
  let suffix;
  try {
    namedIfSlow("run diagnostic write", () => writeFileSync(diagnosticPath, message, { flag: "wx", mode: 0o600 }));
    suffix = ` [full diagnostic in ${name}]`;
  } catch {
    // Raw diagnostic retention must never prevent core terminal publication.
    suffix = " [full diagnostic unavailable: log write failed]";
  }
  return message.slice(0, diagnosticLimit - suffix.length) + suffix;
}

export function reserveCommandResult(result, entry, field, index, runDir, { clippyAdvisory = false, windowsJob = false } = {}) {
  // These are the existing producers' bounds, encoded as their largest
  // representation: control characters require six JSON bytes each.
  const diagnostic = "\0".repeat(diagnosticLimit);
  // Unknown summaries can retain an unsafe accumulated count. The longest
  // finite JSON number also covers that existing representation.
  const integer = -Number.MAX_VALUE;
  const cleanup = { method: posixStopProtocol, scope: "process-group", confirmed: true,
    activeProcesses: integer, receipt: join(runDir, `group-${randomUUID()}.json`) };
  // clippyWarnings bounds JSON.stringify(findings) directly to diagnosticLimit UTF-8 bytes.
  const advisories = clippyAdvisory
    ? { clippy: { warningCount: integer, findings: ["a".repeat(diagnosticLimit - 4)], truncated: false, complete: false } }
    : undefined;
  const completed = { ...entry, state: "failed", ended: new Date().toISOString(), code: integer,
    signal: "SIGRTMAX+2147483647", stopped: true, cleanup, error: diagnostic,
    ...(windowsJob ? { memory: { peakJobCommitBytes: integer, peakProcessCommitBytes: integer } } : {}),
    diagnostics: { text: diagnostic, truncated: true, fallback: "no recognized diagnostic; bounded failure tail" },
    ...(advisories ? { advisories } : {}),
    tests: { executed: integer, passed: integer, failed: integer, ignored: integer,
      runners: integer, filteredOut: integer, failures: integer, why: "inconsistent-summary", runner: "cargo-frames" },
    reported: `the runners' summaries count ${integer} failed tests and the command exited 0` };
  const entries = [...result[field]];
  entries[index] = completed;
  const longestName = (...values) => values.reduce((best, value) =>
    typeof value === "string" && value.length > best.length ? value : best, entry.name);
  const peakJobName = longestName(result.peakCommit?.peakJobSource?.name);
  const peakProcessName = longestName(result.peakCommit?.peakProcessSource?.name);
  const terminal = { ...result, [field]: entries,
    processCleanup: [...(result.processCleanup ?? []), cleanup],
    ...(windowsJob ? {
      runCleanup: { scope: "windows-jobs", confirmed: false, activeProcesses: integer,
        command: { kind: "preflight", name: entry.name }, disposition: "retain-evidence-and-contact-run-owner" },
      peakCommit: {
        peakJobCommitBytes: integer,
        peakJobSource: { kind: "preflight", name: peakJobName },
        peakProcessCommitBytes: integer,
        peakProcessSource: { kind: "preflight", name: peakProcessName },
      },
    } : {}),
    sourceIdAfter: result.sourceIdBefore, ended: new Date().toISOString(), state: "failed", exitCode: 1,
    reason: "input-unverified", error: diagnostic, interrupted: true,
    stop: { protocol: posixStopProtocol, runId: result.runId, id: randomUUID(),
      actor: "\\".repeat(256), reason: "\\".repeat(2000), requestedAt: new Date().toISOString() } };
  if (terminal.input?.kind === "commit") {
    terminal.input = { ...terminal.input, eligible: false, unavailableReason: diagnostic };
  }
  return encodeRunRecord(terminal, "results.json");
}

// Why a run did not pass, as the record's reason token.
const because = (reason, error) => Object.assign(error, { reason });

const positiveIntText = /^\+?[0-9]+$/u;
const signedIntText = /^[+-]?[0-9]+$/u;
const negativeCanonicalIntText = /^-[1-9][0-9]*$/u;
const maxInt32 = 0x7fffffff;
const windowsDefaultBuildJobs = 2;
const windowsDefaultTestThreads = 8;

function lookupEnvCaseInsensitive(env, upperName) {
  let matched;
  for (const [key, value] of Object.entries(env)) {
    if (key.toUpperCase() !== upperName) continue;
    if (key === upperName) return value;
    matched = value;
  }
  return matched;
}

function setEnvCaseInsensitive(env, canonicalName, value) {
  for (const key of Object.keys(env)) {
    if (key.toUpperCase() === canonicalName) delete env[key];
  }
  if (value !== undefined) env[canonicalName] = value;
}

function parsePositiveIntValue(raw) {
  if (typeof raw !== "string" || !positiveIntText.test(raw)) return null;
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed) || parsed <= 0 || parsed > maxInt32) return null;
  return parsed;
}

function parsePositiveIntEnv(name, raw) {
  const parsed = parsePositiveIntValue(raw);
  if (parsed === null) {
    throw because("preflight-failed", new Error(`${name} must be a positive integer; got '${raw}'`));
  }
  return parsed;
}

function parseCargoBuildJobsValue(raw) {
  if (raw === "default") return "default";
  if (typeof raw !== "string" || !signedIntText.test(raw)) return null;
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed) || parsed === 0 || parsed < -maxInt32 || parsed > maxInt32) return null;
  return parsed;
}

function parseCargoBuildJobsEnv(raw) {
  const parsed = parseCargoBuildJobsValue(raw);
  if (parsed === null) {
    throw because("preflight-failed", new Error(`CARGO_BUILD_JOBS must be a non-zero integer or 'default'; got '${raw}'`));
  }
  return parsed;
}

function resolveEffectiveBuildJobs(setting, available) {
  if (setting === "default") return available;
  if (setting < 0) return Math.max(1, available + setting);
  return setting;
}

function validBuildJobsDirective(directive) {
  if (directive === "default") return true;
  if (typeof directive !== "string" || !negativeCanonicalIntText.test(directive)) return false;
  const parsed = Number(directive);
  return Number.isSafeInteger(parsed) && parsed < 0 && parsed >= -maxInt32;
}

const cargoBuildSubcommands = new Set(["test", "check", "clippy", "build", "bench", "doc", "run", "rustc", "rustdoc"]);
const cargoBuiltInAliases = new Map([["b", "build"], ["c", "check"], ["d", "doc"], ["r", "run"], ["t", "test"]]);
const cargoCliValueFlags = new Set([
  "-p", "--package", "-F", "--features", "--target", "--target-dir",
  "--manifest-path", "--color", "--message-format", "--profile",
  "--config", "-Z", "-C", "--artifact-dir", "--lockfile-path", "--exclude",
]);
const libtestCliValueFlags = new Set(["--format", "--color", "--logfile", "--skip", "-Z"]);
const psWrapperValueFlags = new Set([
  "-executionpolicy", "-ep", "-windowstyle", "-w", "-workingdirectory", "-wd",
  "-configurationname", "-settingsfile", "-inputformat", "-outputformat", "-custompipename",
]);

function isWindowsRustWrapperScript(pathText) {
  if (typeof pathText !== "string") return false;
  return pathText.split(/[\\/]/u).at(-1).toLowerCase() === "test-rust.ps1";
}

function extractCargoParallelismArgs(stages) {
  if (!Array.isArray(stages) || stages.length !== 1) return null;
  const stage = stages[0];
  if (!stage || typeof stage.command !== "string" || !Array.isArray(stage.args)
      || !stage.args.every((arg) => typeof arg === "string")) {
    return null;
  }
  const name = runnerName(stage.command);
  if (name === "cargo") {
    const args = stage.args;
    let index = args[0]?.startsWith("+") ? 1 : 0;
    let subcommand = null;
    for (; index < args.length; index += 1) {
      const arg = args[index];
      if (arg === "--") return null;
      if (!arg.startsWith("-")) {
        subcommand = arg;
        index += 1;
        break;
      }
      if (arg.startsWith("--")) {
        if (cargoGlobalExitLong.has(optionName(arg))) return null;
        if (cargoGlobalLongValued.has(arg)) index += 1;
        continue;
      }
      const cluster = inspectShortCluster(arg, cargoGlobalShortValued, cargoExitShort);
      if (cluster.kind === "exit") return null;
      if (cluster.kind === "attached" && cluster.flag === "Z" && cluster.value === "help") return null;
      if (cluster.kind === "consumes-next") {
        if (cluster.flag === "Z" && args[index + 1] === "help") return null;
        index += 1;
      }
    }
    const canonicalSubcommand = cargoBuiltInAliases.get(subcommand) ?? subcommand;
    if (!cargoBuildSubcommands.has(canonicalSubcommand)) return null;
    return { args: args.slice(index), supportsLibtest: canonicalSubcommand === "test" };
  }
  if (name === "pwsh" || name === "powershell") {
    const args = stage.args;
    let wrapperArgs = null;
    for (let i = 0; i < args.length; i += 1) {
      const arg = args[i];
      const lower = arg.toLowerCase();
      if (lower === "-file" || lower === "-f") {
        if (i + 1 >= args.length || !isWindowsRustWrapperScript(args[i + 1])) return null;
        wrapperArgs = args.slice(i + 2);
        break;
      }
      if (lower.startsWith("-file:") || lower.startsWith("-f:")) {
        const script = arg.slice(arg.indexOf(":") + 1);
        if (!isWindowsRustWrapperScript(script)) return null;
        wrapperArgs = args.slice(i + 1);
        break;
      }
      if (lower === "-command" || lower === "-c" || lower === "-encodedcommand" || lower === "-ec") return null;
      if (psWrapperValueFlags.has(lower)) {
        i += 1;
        continue;
      }
      if (!arg.startsWith("-")) {
        if (!isWindowsRustWrapperScript(arg)) return null;
        wrapperArgs = args.slice(i + 1);
        break;
      }
    }
    if (!wrapperArgs || wrapperArgs[0] === "--phase") return null;
    return { args: wrapperArgs, supportsLibtest: true };
  }
  return null;
}

function scanCargoCliParallelismOverrides(extracted, available) {
  if (!extracted) return {};
  const { args, supportsLibtest } = extracted;
  let inLibtest = false;
  let cliBuildJobsCount = 0;
  let cliBuildJobs = "";
  let cliTestThreadsCount = 0;
  let cliTestThreads = "";
  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (!inLibtest) {
      if (arg === "--") {
        if (!supportsLibtest) break;
        inLibtest = true;
        continue;
      }
      if (arg === "--jobs" || /^-[vqr]*j$/u.test(arg)) {
        cliBuildJobsCount += 1;
        cliBuildJobs = i + 1 < args.length ? args[++i] : "";
        continue;
      }
      if (arg.startsWith("--jobs=")) {
        cliBuildJobsCount += 1;
        cliBuildJobs = arg.slice("--jobs=".length);
        continue;
      }
      const shortJobs = /^-[vqr]*j=?([\s\S]+)$/u.exec(arg);
      if (shortJobs) {
        cliBuildJobsCount += 1;
        cliBuildJobs = shortJobs[1];
        continue;
      }
      if (cargoCliValueFlags.has(arg)) {
        if (i + 1 < args.length) i += 1;
        continue;
      }
    } else {
      if (arg === "--") break;
      if (arg === "--test-threads") {
        cliTestThreadsCount += 1;
        cliTestThreads = i + 1 < args.length ? args[++i] : "";
        continue;
      }
      if (arg.startsWith("--test-threads=")) {
        cliTestThreadsCount += 1;
        cliTestThreads = arg.slice("--test-threads=".length);
        continue;
      }
      if (libtestCliValueFlags.has(arg)) {
        if (i + 1 < args.length) i += 1;
        continue;
      }
    }
  }
  const overrides = {};
  if (cliBuildJobsCount > 1) {
    overrides.buildJobs = "invalid";
    overrides.buildJobsDirective = undefined;
    overrides.buildJobsSource = "--jobs";
  } else if (cliBuildJobsCount === 1) {
    const parsed = parseCargoBuildJobsValue(cliBuildJobs);
    if (parsed !== null) {
      overrides.buildJobs = resolveEffectiveBuildJobs(parsed, available);
      overrides.buildJobsDirective = (parsed === "default" || parsed < 0) ? String(parsed) : undefined;
    } else {
      overrides.buildJobs = "invalid";
      overrides.buildJobsDirective = undefined;
    }
    overrides.buildJobsSource = "--jobs";
  }
  if (cliTestThreadsCount > 1) {
    overrides.testThreads = "invalid";
    overrides.testThreadsSource = "--test-threads";
  } else if (cliTestThreadsCount === 1) {
    const parsed = parsePositiveIntValue(cliTestThreads);
    overrides.testThreads = parsed !== null ? parsed : "invalid";
    overrides.testThreadsSource = "--test-threads";
  }
  return overrides;
}

// Cap Cargo compilation and test-runner concurrency conservatively on Windows
// so default FULL runs do not exhaust commit memory on high-core hosts.
// Non-Windows platforms are returned untouched unless explicitly opted in.
export function resolveWindowsParallelism(env, { platform = process.platform, cpus = availableParallelism(), stages = null } = {}) {
  if (platform !== "win32") return { env, windowsParallelism: null };
  const available = Number.isSafeInteger(cpus) && cpus > 0 ? cpus : 1;
  const nextEnv = { ...env };
  const rawBuildJobs = lookupEnvCaseInsensitive(env, "CARGO_BUILD_JOBS");
  let buildJobs, buildJobsDirective, buildJobsSource, forwardedBuildJobs;
  if (rawBuildJobs !== undefined && rawBuildJobs !== "") {
    const parsedBuildJobs = parseCargoBuildJobsEnv(rawBuildJobs);
    forwardedBuildJobs = String(parsedBuildJobs);
    buildJobs = resolveEffectiveBuildJobs(parsedBuildJobs, available);
    if (parsedBuildJobs === "default" || parsedBuildJobs < 0) {
      buildJobsDirective = forwardedBuildJobs;
    }
    buildJobsSource = "CARGO_BUILD_JOBS";
  } else {
    buildJobs = Math.max(1, Math.min(windowsDefaultBuildJobs, available));
    forwardedBuildJobs = String(buildJobs);
    buildJobsSource = "default";
  }
  setEnvCaseInsensitive(nextEnv, "CARGO_BUILD_JOBS", forwardedBuildJobs);

  const rawEngramThreads = lookupEnvCaseInsensitive(env, "ENGRAM_TEST_THREADS");
  const rawRustThreads = lookupEnvCaseInsensitive(env, "RUST_TEST_THREADS");
  let testThreads, testThreadsSource;
  if (rawEngramThreads !== undefined && rawEngramThreads !== "") {
    testThreads = parsePositiveIntEnv("ENGRAM_TEST_THREADS", rawEngramThreads);
    testThreadsSource = "ENGRAM_TEST_THREADS";
    setEnvCaseInsensitive(nextEnv, "ENGRAM_TEST_THREADS", String(testThreads));
    setEnvCaseInsensitive(nextEnv, "RUST_TEST_THREADS", String(testThreads));
  } else if (rawRustThreads !== undefined && rawRustThreads !== "") {
    testThreads = parsePositiveIntEnv("RUST_TEST_THREADS", rawRustThreads);
    testThreadsSource = "RUST_TEST_THREADS";
    setEnvCaseInsensitive(nextEnv, "ENGRAM_TEST_THREADS", undefined);
    setEnvCaseInsensitive(nextEnv, "RUST_TEST_THREADS", String(testThreads));
  } else {
    testThreads = Math.max(1, Math.min(windowsDefaultTestThreads, available));
    testThreadsSource = "default";
    setEnvCaseInsensitive(nextEnv, "ENGRAM_TEST_THREADS", String(testThreads));
    setEnvCaseInsensitive(nextEnv, "RUST_TEST_THREADS", String(testThreads));
  }

  // Reflect CLI overrides on a focused Cargo or test-rust.ps1 command in the
  // reported metadata while keeping the forwarded environment and argv intact.
  const cliOverrides = scanCargoCliParallelismOverrides(extractCargoParallelismArgs(stages), available);
  if (cliOverrides.buildJobsSource) {
    buildJobs = cliOverrides.buildJobs;
    buildJobsDirective = cliOverrides.buildJobsDirective;
    buildJobsSource = cliOverrides.buildJobsSource;
  }
  if (cliOverrides.testThreadsSource) {
    testThreads = cliOverrides.testThreads;
    testThreadsSource = cliOverrides.testThreadsSource;
  }

  return {
    env: nextEnv,
    windowsParallelism: {
      buildJobs,
      ...(buildJobsDirective !== undefined ? { buildJobsDirective } : {}),
      buildJobsSource,
      testThreads,
      testThreadsSource,
    },
  };
}

function recordPeakCommit(result, kind, name, memory) {
  if (!memory) return;
  const { peakJobCommitBytes, peakProcessCommitBytes } = memory;
  const current = result.peakCommit
    ? {
      peakJobCommitBytes: result.peakCommit.peakJobCommitBytes ?? null,
      peakJobSource: result.peakCommit.peakJobSource ? { ...result.peakCommit.peakJobSource } : null,
      peakProcessCommitBytes: result.peakCommit.peakProcessCommitBytes ?? null,
      peakProcessSource: result.peakCommit.peakProcessSource ? { ...result.peakCommit.peakProcessSource } : null,
    }
    : { peakJobCommitBytes: null, peakJobSource: null, peakProcessCommitBytes: null, peakProcessSource: null };
  let updated = false;
  if (Number.isSafeInteger(peakJobCommitBytes) && peakJobCommitBytes >= 0
      && (current.peakJobCommitBytes === null || peakJobCommitBytes > current.peakJobCommitBytes)) {
    current.peakJobCommitBytes = peakJobCommitBytes;
    current.peakJobSource = { kind, name };
    updated = true;
  }
  if (Number.isSafeInteger(peakProcessCommitBytes) && peakProcessCommitBytes >= 0
      && (current.peakProcessCommitBytes === null || peakProcessCommitBytes > current.peakProcessCommitBytes)) {
    current.peakProcessCommitBytes = peakProcessCommitBytes;
    current.peakProcessSource = { kind, name };
    updated = true;
  }
  if (updated) result.peakCommit = current;
}

function validPeakCommitSource(source) {
  if (!source || typeof source !== "object") return null;
  const { kind, name } = source;
  if (typeof name !== "string") return null;
  if (kind === "stage" && recordToken.test(name)) return `${kind}:${name}`;
  if (kind === "preflight" && (recordToken.test(name) || binaryEnvName.test(name))) return `${kind}:${name}`;
  return null;
}

function formatWindowsParallelismLine(wp) {
  if (!wp || typeof wp !== "object") return null;
  const { buildJobs, buildJobsDirective, buildJobsSource, testThreads, testThreadsSource } = wp;
  const validTestThreads = testThreads === "invalid"
    ? testThreadsSource === "--test-threads"
    : (Number.isSafeInteger(testThreads) && testThreads > 0 && testThreads <= maxInt32
        && ["default", "ENGRAM_TEST_THREADS", "RUST_TEST_THREADS", "--test-threads"].includes(testThreadsSource));
  if (!validTestThreads) return null;

  let buildJobsText;
  if (Number.isSafeInteger(buildJobs) && buildJobs > 0 && buildJobs <= maxInt32
      && ["default", "CARGO_BUILD_JOBS", "--jobs"].includes(buildJobsSource)) {
    if (buildJobsDirective !== undefined) {
      if ((buildJobsSource !== "CARGO_BUILD_JOBS" && buildJobsSource !== "--jobs")
          || !validBuildJobsDirective(buildJobsDirective)) {
        return null;
      }
      buildJobsText = `${buildJobs} (${buildJobsSource}=${buildJobsDirective})`;
    } else {
      buildJobsText = `${buildJobs} (${buildJobsSource})`;
    }
  } else if (buildJobs === "invalid" && buildJobsSource === "--jobs" && buildJobsDirective === undefined) {
    buildJobsText = "invalid (--jobs)";
  } else if (buildJobsDirective === undefined && buildJobsSource === "CARGO_BUILD_JOBS"
      && (buildJobs === "default" || (Number.isSafeInteger(buildJobs) && buildJobs < 0 && buildJobs >= -maxInt32))) {
    // Historical retained records stored the raw Cargo directive in buildJobs without an effective count.
    buildJobsText = `unknown (CARGO_BUILD_JOBS=${buildJobs})`;
  } else {
    return null;
  }
  return `windows-parallelism: build_jobs=${buildJobsText} test_threads=${testThreads} (${testThreadsSource})`;
}

function formatPeakCommitLine(pc) {
  if (!pc || typeof pc !== "object") return null;
  const { peakJobCommitBytes, peakJobSource, peakProcessCommitBytes, peakProcessSource } = pc;
  const validJob = Number.isSafeInteger(peakJobCommitBytes) && peakJobCommitBytes >= 0;
  const validProcess = Number.isSafeInteger(peakProcessCommitBytes) && peakProcessCommitBytes >= 0;
  if (!validJob && !validProcess) return null;
  const formatMiB = (bytes) => `${(bytes / (1024 * 1024)).toFixed(1)}MiB (${bytes}B)`;
  const jobSource = validJob ? validPeakCommitSource(peakJobSource) : null;
  const processSource = validProcess ? validPeakCommitSource(peakProcessSource) : null;
  const jobText = validJob ? `${formatMiB(peakJobCommitBytes)}${jobSource ? ` [${jobSource}]` : ""}` : "unknown";
  const processText = validProcess ? `${formatMiB(peakProcessCommitBytes)}${processSource ? ` [${processSource}]` : ""}` : "unknown";
  return `peak-commit: job=${jobText} process=${processText}`;
}

export function requiredStages(platform = process.platform) {
  const rustCommand = platform === "win32" ? "pwsh" : "sh";
  const rustArgs = platform === "win32" ? ["-NoProfile", "-File", "scripts/test-rust.ps1"] : ["scripts/test-rust.sh"];
  return [
    ["fmt", "lint", "cargo", ["fmt", "--check"]],
    ["check", "build", "cargo", ["check", "--all-targets", "--all-features"]],
    ["clippy", "lint", "cargo", ["clippy", "--all-targets", "--all-features", "--message-format=json", "--", "--cap-lints", "warn"]],
    ["rust", "test", rustCommand, [...rustArgs, "--phase", "ordinary"]],
    ["rust-scale", "test", rustCommand, [...rustArgs, "--phase", "scale"]],
    ["freeze", "test", process.execPath, [
      "--test",
      "scripts/test-launcher-tests/launcher-registration.test.mjs",
      "scripts/test-launcher-tests/launcher-execution.test.mjs",
      "scripts/test-launcher-tests/launcher-completion.test.mjs",
      "scripts/test-launcher-tests/launcher-recovery.test.mjs",
      "scripts/test-launcher-tests/launcher-stop-commit.test.mjs",
      "scripts/eo-cutover-values.test.mjs",
      "scripts/eo-cutover.test.mjs",
      "scripts/source-input.test.mjs",
    ]],
    ["mcp", "test", process.execPath, ["--test", "scripts/mcp-dogfood.test.mjs"]],
    ["control", "test", process.execPath, ["--test", "scripts/control-dogfood.test.mjs"]],
    ["parity", "test", process.execPath, ["--test", "scripts/parity.test.mjs"]],
    ["docs", "other", process.execPath, ["scripts/check-doc-links.mjs"]],
    // Scale phases name their tests and Node stages name their files. The
    // ordinary Rust phase selects nothing by itself (on Windows its wrapper
    // adds the isolated pass, whose filtered-out count the runner reports).
    // Keep this true even if unrun.
  ].map(([name, kind, command, args]) => ({ name, kind, command, args,
    ...(kind === "test" ? { selects: name !== "rust" } : {}) }));
}

// The record a host reads: what each stage was and what its runner reported.
// docs/development.md gives the grammar and who may treat it as evidence.
const stageKinds = new Set(["test", "build", "lint", "typecheck", "other"]);
const recordToken = /^[a-z0-9][a-z0-9-]*$/u;
const binaryEnvName = /^[A-Z][A-Z0-9_]*$/u;
// Either separator ends a directory on every host: a record names the runner
// the same way wherever it was produced.
const runnerName = (command) => command.split(/[\\/]/u).at(-1).toLowerCase().replace(/\.(?:exe|cmd|bat)$/u, "");
// These repository wrappers run Cargo's test binaries serially. Direct Cargo
// tests have the same framing contract; other wrappers' logs do not establish it.
const cargoPhase = ({ command, args }) => ["win32", "linux"].some((platform) =>
  requiredStages(platform).slice(3, 5).some((stage) => runnerName(command) === runnerName(stage.command)
    && args.length === stage.args.length && args.every((arg, index) => arg === stage.args[index])));
// Options whose value is the next argument, and the arguments that select a
// part of the tests. Any other option changes how tests run, not which.
const runners = {
  cargo: {
    valued: new Set(["-j", "--jobs", "-F", "--features", "--target", "--profile", "--manifest-path", "--target-dir",
      "--color", "--config", "-Z", "--message-format", "--test-threads", "--format", "--logfile"]),
    // `--all-targets` runs every target but not the doctests.
    selecting: new Set(["--lib", "--bins", "--bin", "--tests", "--test", "--examples", "--example", "--benches",
      "--bench", "--all-targets", "--doc", "-p", "--package", "--exclude", "--ignored", "--skip", "--exact"]),
  },
  node: {
    valued: new Set(["--test-reporter", "--test-reporter-destination", "--test-concurrency", "--test-timeout",
      "--test-name-pattern", "--test-skip-pattern", "--test-shard", "-r", "--require", "--import", "--loader",
      "--experimental-loader", "--env-file", "-C", "--conditions"]),
    selecting: new Set(["--test-name-pattern", "--test-skip-pattern", "--test-only", "--test-shard"]),
    // Options known to take no value. Before `--test`, any option that is
    // neither here nor valued might take `--test` as its value.
    plain: new Set(["--test", "--test-only", "--test-force-exit", "--test-update-snapshots",
      "--experimental-test-coverage", "--experimental-strip-types", "--no-warnings", "--enable-source-maps",
      "--trace-warnings", "--trace-uncaught", "--throw-deprecation"]),
  },
};
// `--name=value` and the attached short form `-nVALUE` name the option too.
const optionName = (arg) => arg.startsWith("--") ? arg.split("=", 1)[0]
  : /^-[A-Za-z]./u.test(arg) ? arg.slice(0, 2) : arg;

// Node's own options end at `--` or at the script; `--test` counts only
// there, and only after options this table knows: behind an option it does
// not know, `--test` could be that option's value.
function nodeRunsTests(args) {
  const { valued, plain } = runners.node;
  // Each reporter prints a summary of its own, so with more than one the
  // log would count the one runner's tests once for each.
  const options = args.includes("--") ? args.slice(0, args.indexOf("--")) : args;
  if (options.filter((arg) => optionName(arg) === "--test-reporter").length > 1) return false;
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (arg === "--" || !arg.startsWith("-")) return false;
    if (arg === "--test") return true;
    if (valued.has(arg)) index += 1;
    else if (!plain.has(arg) && !(arg.includes("=") && valued.has(optionName(arg)))) return false;
  }
  return false;
}

// Cargo global and clippy options that consume a required following argument,
// plus info-only options that print help/version/explanations and exit.
const cargoGlobalLongValued = new Set(["--color", "--config"]);
const cargoGlobalShortValued = new Set(["C", "Z"]);
const cargoGlobalExitLong = new Set(["--help", "--version", "--list", "--explain"]);
const cargoClippyLongValued = new Set(["--color", "--config", "--exclude", "--features",
  "--jobs", "--profile", "--target-dir", "--manifest-path", "--lockfile-path"]);
const cargoClippyShortValued = new Set(["C", "Z", "F", "j", "m"]);
const cargoClippyOptionalShortValued = new Set(["p"]);
const cargoClippyExitLong = new Set(["--help", "--version", "--explain"]);
const cargoExitShort = new Set(["h", "V"]);
// Cargo JSON formats that keep rustc compiler-message JSON records.
// json-render-diagnostics suppresses compiler-message JSON and renders text instead.
const cargoJsonMessageFormats = new Set(["json", "json-diagnostic-short", "json-diagnostic-rendered-ansi"]);

function inspectShortCluster(arg, valuedShorts, exitShorts, optionalValuedShorts = null) {
  for (let pos = 1; pos < arg.length; pos += 1) {
    const flag = arg[pos];
    if (exitShorts.has(flag)) return { kind: "exit" };
    if (valuedShorts.has(flag)) {
      if (pos === arg.length - 1) return { kind: "consumes-next", flag };
      const attached = arg.slice(pos + 1);
      return { kind: "attached", flag, value: attached.startsWith("=") ? attached.slice(1) : attached };
    }
    if (optionalValuedShorts?.has(flag)) {
      const attached = arg.slice(pos + 1);
      return { kind: "attached", flag, value: attached.startsWith("=") ? attached.slice(1) : attached };
    }
  }
  return { kind: "flags" };
}

function cargoMessageFormatIsJson(value) {
  if (typeof value !== "string" || value.length === 0) return false;
  return value.split(",").every((part) => cargoJsonMessageFormats.has(part.toLowerCase()));
}

function cargoClippyJson(command, args) {
  if (typeof command !== "string" || !Array.isArray(args) || runnerName(command) !== "cargo") return false;
  const separator = args.indexOf("--");
  const own = separator >= 0 ? args.slice(0, separator) : args;
  let index = own[0]?.startsWith("+") ? 1 : 0;
  let subcommand = null;
  for (; index < own.length; index += 1) {
    const arg = own[index];
    if (!arg.startsWith("-")) {
      subcommand = arg;
      index += 1;
      break;
    }
    if (arg.startsWith("--")) {
      if (cargoGlobalExitLong.has(optionName(arg))) return false;
      if (cargoGlobalLongValued.has(arg)) index += 1;
      continue;
    }
    const cluster = inspectShortCluster(arg, cargoGlobalShortValued, cargoExitShort);
    if (cluster.kind === "exit") return false;
    if (cluster.kind === "attached" && cluster.flag === "Z" && cluster.value === "help") return false;
    if (cluster.kind === "consumes-next") {
      if (cluster.flag === "Z" && own[index + 1] === "help") return false;
      index += 1;
    }
  }
  if (subcommand !== "clippy") return false;
  let hasJson = false;
  let hasNonJson = false;
  for (; index < own.length; index += 1) {
    const arg = own[index];
    if (arg === "--message-format") {
      const value = own[index + 1];
      index += 1;
      if (cargoMessageFormatIsJson(value)) hasJson = true;
      else hasNonJson = true;
      continue;
    }
    if (arg.startsWith("--message-format=")) {
      if (cargoMessageFormatIsJson(arg.slice("--message-format=".length))) hasJson = true;
      else hasNonJson = true;
      continue;
    }
    if (arg.startsWith("--")) {
      if (cargoClippyExitLong.has(optionName(arg))) return false;
      if (cargoClippyLongValued.has(arg)) index += 1;
      continue;
    }
    if (arg.startsWith("-")) {
      const cluster = inspectShortCluster(arg, cargoClippyShortValued, cargoExitShort, cargoClippyOptionalShortValued);
      if (cluster.kind === "exit") return false;
      if (cluster.kind === "attached" && cluster.flag === "Z" && cluster.value === "help") return false;
      if (cluster.kind === "consumes-next") {
        if (cluster.flag === "Z" && own[index + 1] === "help") return false;
        index += 1;
      }
    }
  }
  return hasJson && !hasNonJson;
}

export function isClippyStage(stage) {
  return Boolean(stage) && ((stage.name === "clippy" && stage.kind === "lint")
    || cargoClippyJson(stage.command, stage.args));
}

// A focused command's kind comes from this fixed table. Only a runner the
// launcher starts itself is a test: its exit is the runner's own. A wrapper,
// `npm test` included, may run anything and end as it likes, so it is
// `other`, as every unknown command is.
export function commandKind(command, args) {
  const name = runnerName(command);
  const first = args.find((arg) => !arg.startsWith("+"));
  if (name === "cargo") {
    return { test: "test", clippy: "lint", fmt: "lint", check: "build", build: "build" }[first] ?? "other";
  }
  if (name === "node") return nodeRunsTests(args) ? "test" : "other";
  return "other";
}

// Whether the command line itself selects a part of the tests: a test name,
// a test file, or an option that restricts what runs. A wrapper script's own
// selection is not visible here; its runners report it.
export function selectsTests(command, args) {
  const name = runnerName(command);
  if (commandKind(command, args) !== "test") return false;
  const { valued, selecting } = runners[name];
  const rest = name === "node" ? args : args.slice(args.indexOf("test") + 1);
  for (let index = 0; index < rest.length; index += 1) {
    const arg = rest[index];
    if (arg === "--") continue;
    if (!arg.startsWith("-") || selecting.has(optionName(arg))) return true;
    if (valued.has(arg)) index += 1;
  }
  return false;
}

const longestLine = 16384;
// Reads a log line by line in bounded memory. A line longer than the bound is
// reported as too long and its content is never interpreted.
const lineHead = 256;
async function eachLine(log, accept) {
  let pending = "", continuation = false;
  for await (const chunk of createReadStream(log, { encoding: "utf8", highWaterMark: 8192 })) {
    pending += chunk;
    let end;
    while ((end = pending.indexOf("\n")) >= 0) {
      if (continuation) continuation = false;
      else if (end > longestLine) accept(pending.slice(0, lineHead), true);
      else accept(pending.slice(0, end).replace(/\r$/u, ""), false);
      pending = pending.slice(end + 1);
    }
    if (pending.length > longestLine) {
      if (!continuation) accept(pending.slice(0, lineHead), true);
      pending = ""; continuation = true;
    }
  }
  if (pending && !continuation) {
    if (pending.length > longestLine) accept(pending.slice(0, lineHead), true);
    else accept(pending.replace(/\r$/u, ""), false);
  }
}

// Reads the complete log once after the stage closed. Generic counts require
// every runner summary in the log to be complete, valid and consistent;
// otherwise it is unknown, with the first reason met. Nothing but a runner's
// own summary is read: no line of a log is taken for a test or a failure.
// A summary is known by its shape, so text of that shape which a test prints
// at the start of a line is counted as one. `failures` is the failed count
// of every complete summary whose failed count reads, whatever became of the
// executed count. For direct Cargo tests and the repository's serial Cargo
// phases, Running frames own the first announcement and one outer summary.
// Unequal child announcements without summaries do not replace it or add tests.
// Doc-tests frames accept sequential complete announcement/summary pairs;
// overlapping announcements invalidate the whole frame. Text alone cannot
// distinguish a byte-identical forwarded transcript from rustdoc's output.
// Any ambiguous summary attribution still gives no numeric count.
// A log that cannot be read gives no count.
export async function countTests(log, { cargoFrames = false } = {}) {
  const counted = { passed: 0, failed: 0, ignored: 0, runners: 0, filteredOut: 0 };
  const nodeFields = ["tests", "suites", "pass", "fail", "cancelled", "skipped", "todo", "duration_ms"];
  // `running` is the size libtest announced and has not yet reported on;
  // `streams` counts TAP runners that started and have not yet summarized.
  let why = null, running = null, streams = 0, block = null, failures = 0, frame = null;
  const unknown = (reason) => { why ??= reason; };
  const uncertainFrame = (reason) => { unknown(reason); if (frame) frame.invalid = true; };
  const add = (passed, failed, ignored, filteredOut, runners = 1) => {
    counted.passed += passed; counted.failed += failed; counted.ignored += ignored;
    counted.filteredOut += filteredOut; counted.runners += runners;
  };
  const finishFrame = () => {
    if (!frame) return;
    if (frame.docTests) {
      if (frame.announced !== null || frame.runners === 0) uncertainFrame("incomplete-summary");
      else if (!frame.invalid) add(...frame.totals, frame.runners);
    } else if (frame.result === null) uncertainFrame("incomplete-summary");
    else if (!frame.invalid) add(...frame.result);
    frame = null;
  };
  const read = (raw, tooLong) => {
    const line = raw.replace(/\x1b\[[0-9;]*[A-Za-z]/gu, "");
    const cargoMarker = /^\s*(?:Running|Doc-tests)(?:\s|$)/u.test(line);
    if (tooLong) {
      // Only its beginning is known. Inside a summary, or beginning as one,
      // it is a summary line that does not read.
      if (block || /^(?:test result:|(?:ℹ|#) tests(?:\s|$))/u.test(line)) {
        if (cargoFrames) uncertainFrame("malformed-summary");
        else unknown("malformed-summary");
      }
      if (cargoFrames && (cargoMarker || /^running(?:\s|$)/u.test(line) || line.startsWith("test result:")))
        uncertainFrame("malformed-summary");
      if (block?.mark === "#") streams -= 1;
      if (line.startsWith("test result:")) running = null;
      block = null;
      return;
    }
    if (cargoFrames && cargoMarker) {
      finishFrame();
      frame = { docTests: /^\s*Doc-tests(?:\s|$)/u.test(line), announced: null,
        result: null, totals: [0, 0, 0, 0], runners: 0, invalid: false };
      if (!/^\s*Running .+ \(.+\)$/u.test(line) && !/^\s*Doc-tests \S.*$/u.test(line))
        uncertainFrame("malformed-summary");
      return;
    }
    if (block) {
      const field = nodeFields[block.values.length];
      const value = new RegExp(`^${block.mark} ${field} (\\d+(?:\\.\\d+)?)$`, "u").exec(line)?.[1];
      if (value === undefined) { unknown("incomplete-summary"); block = null; }
      else {
        block.values.push(Number(value));
        if (block.values.length === nodeFields.length) {
          const [tests, suites, pass, fail, cancelled, skipped, todo] = block.values;
          if (Number.isSafeInteger(fail)) failures += fail;
          if (![tests, suites, pass, fail, cancelled, skipped, todo].every(Number.isSafeInteger)) unknown("malformed-summary");
          else {
            if (tests !== pass + fail + cancelled + skipped + todo) unknown("inconsistent-summary");
            else if (cancelled !== 0) unknown("cancelled-tests");
            else if (!cargoFrames) add(pass, fail, skipped + todo, 0);
          }
          if (block.mark === "#") streams -= 1;
          block = null;
        }
        return;
      }
    }
    const first = /^(ℹ|#) tests (\d+)$/u.exec(line);
    if (first) {
      if (cargoFrames) uncertainFrame("ambiguous-summary");
      block = { mark: first[1], values: [Number(first[2])] }; return;
    }
    // A summary's first line that does not read is still a summary's.
    if (/^(?:ℹ|#) tests(?:\s|$)/u.test(line)) {
      if (cargoFrames) uncertainFrame("malformed-summary");
      else unknown("malformed-summary");
      return;
    }
    if (line === "TAP version 13") { streams += 1; return; }
    const announced = /^running (\d+) tests?$/u.exec(line);
    if (announced) {
      if (cargoFrames) {
        const size = Number(announced[1]);
        if (!Number.isSafeInteger(size)) uncertainFrame("malformed-summary");
        else if (!frame) unknown("incomplete-summary");
        else if (frame.docTests && frame.announced !== null) uncertainFrame("ambiguous-summary");
        else if (!frame.docTests && (frame.result !== null || frame.announced === size)) uncertainFrame("ambiguous-summary");
        else if (frame.announced === null) frame.announced = size;
        return;
      }
      if (running !== null) unknown("incomplete-summary");
      running = Number(announced[1]);
      return;
    }
    if (cargoFrames && /^running(?:\s|$)/u.test(line)) { uncertainFrame("malformed-summary"); return; }
    if (!line.startsWith("test result:")) return;
    const result = /^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out; finished in \d+(?:\.\d+)?s$/u.exec(line);
    const [passed, failed, ignored, measured, filteredOut] = (result ?? []).slice(1).map(Number);
    if (result && Number.isSafeInteger(failed)) failures += failed;
    if (cargoFrames) {
      if (!result || ![passed, failed, ignored, measured, filteredOut, passed + failed + ignored].every(Number.isSafeInteger))
        uncertainFrame("malformed-summary");
      else if (measured !== 0) uncertainFrame("benchmarks");
      else if (!frame || frame.announced === null)
        uncertainFrame(frame?.docTests && frame.runners > 0 ? "ambiguous-summary" : "incomplete-summary");
      else if (frame.result !== null) uncertainFrame("ambiguous-summary");
      else if (frame.announced !== passed + failed + ignored) uncertainFrame("ambiguous-summary");
      else if (frame.docTests) {
        frame.totals = frame.totals.map((total, index) => total + [passed, failed, ignored, filteredOut][index]);
        frame.runners += 1;
        frame.announced = null;
        if (![...frame.totals, frame.runners, frame.totals[0] + frame.totals[1]].every(Number.isSafeInteger))
          uncertainFrame("malformed-summary");
      } else frame.result = [passed, failed, ignored, filteredOut];
      return;
    }
    if (!result || ![passed, failed, ignored, measured, filteredOut].every(Number.isSafeInteger)) unknown("malformed-summary");
    else {
      if (measured !== 0) unknown("benchmarks");
      else if (running !== passed + failed + ignored) unknown("inconsistent-summary");
      else add(passed, failed, ignored, filteredOut);
    }
    running = null;
  };
  // An unreadable log gives no count; the stage keeps its exit.
  try { await eachLine(log, read); } catch { unknown("no-summary"); }
  finishFrame();
  if (block || running !== null || streams !== 0) unknown("incomplete-summary");
  if (!Object.values(counted).every(Number.isSafeInteger)) unknown("malformed-summary");
  const { passed, failed, ignored, runners: summaries, filteredOut } = counted;
  if (!Number.isSafeInteger(passed + failed)) unknown("malformed-summary");
  if (summaries === 0) unknown("no-summary");
  if (!Number.isSafeInteger(failures)) failures = Number.MAX_SAFE_INTEGER;
  return why
    ? { executed: "unknown", why, runners: summaries, filteredOut, failures }
    : { executed: passed + failed, passed, failed, ignored, runners: summaries, filteredOut, failures };
}

// Extracts per-test and per-binary timings from a completed stage log so every
// run records its slowest tests in timings.json without inflating results.json.
const SLOW_TEST_THRESHOLD_MS = 10_000;
export async function extractStageTimings(log, stageName) {
  const binaries = [];
  const tests = [];
  const nodeGroups = new Map();
  let nodeFailureDetails = false;
  let current = stageName;
  const read = (raw, tooLong) => {
    if (tooLong) return;
    const line = raw.replace(/\x1b\[[0-9;]*[A-Za-z]/gu, "");
    if (/^\s*(?:Running|Doc-tests)\s/u.test(line)) { current = line.trim(); return; }
    const rustBin = /^test result: (?:ok|FAILED)\. \d+ passed; \d+ failed; \d+ ignored; \d+ measured; \d+ filtered out; finished in (\d+(?:\.\d+)?)s$/u.exec(line);
    if (rustBin) {
      binaries.push({ stage: stageName, target: current, ms: Math.round(Number(rustBin[1]) * 1000) });
      return;
    }
    const slowRust = /^test (\S+) has been running for over (\d+) seconds$/u.exec(line);
    if (slowRust) {
      tests.push({ kind: "rust-slow-warning", stage: stageName, name: slowRust[1], ms: Number(slowRust[2]) * 1000, atLeast: true });
      return;
    }
    const https = /^isolated HTTPS data workflow (\S+) elapsed_ms=(\d+)/u.exec(line);
    if (https) {
      tests.push({ kind: "rust-https", stage: stageName, name: https[1], ms: Number(https[2]) });
      return;
    }
    const nextest = /^\s*(?:PASS|FAIL|SLOW)\s+\[\s*(\d+(?:\.\d+)?)s\]\s+(\S+\s+\S+)/u.exec(line);
    if (nextest) {
      tests.push({ kind: "rust-test", stage: stageName, name: nextest[2], ms: Math.round(Number(nextest[1]) * 1000) });
      return;
    }
    // The spec reporter repeats failures with more detail after its summary.
    if (line === "✖ failing tests:") nodeFailureDetails = true;
    if (nodeFailureDetails) return;
    // The Node spec reporter opens a group before printing its children.
    // Its closing duration covers the group, so it is not an individual case.
    const nodeGroup = /^([ \t]*)▶ (.+)$/u.exec(line);
    if (nodeGroup) {
      nodeGroups.set(nodeGroup[1], nodeGroup[2]);
      return;
    }
    const nodeTestLine = /^([ \t]*)[✔✖]\s+(.+?)\s+\((\d+(?:\.\d+)?)ms\)$/u.exec(line);
    if (nodeTestLine) {
      const [, indent, name, ms] = nodeTestLine;
      const group = nodeGroups.get(indent);
      nodeGroups.delete(indent);
      if (group === name) return;
      tests.push({ kind: "node-test", stage: stageName, name, ms: Math.round(Number(ms)) });
    }
  };
  try { await eachLine(log, read); } catch { /* best-effort timing extraction */ }
  return { binaries, tests };
}

export async function writeRunTimings(runDir, result) {
  const stageSummaries = [];
  const allBinaries = [];
  const allTests = [];
  for (const entry of result.stages ?? []) {
    const ms = entry.started && entry.ended ? Math.max(0, Date.parse(entry.ended) - Date.parse(entry.started)) : null;
    stageSummaries.push({ name: entry.name, state: entry.state, ms, executed: entry.tests?.executed ?? null,
      ...(entry.memory ? { memory: entry.memory } : {}) });
    if (typeof entry.log === "string" && exists(entry.log)) {
      const extracted = await extractStageTimings(entry.log, entry.name);
      allBinaries.push(...extracted.binaries);
      allTests.push(...extracted.tests);
    }
  }
  allBinaries.sort((a, b) => b.ms - a.ms);
  allTests.sort((a, b) => b.ms - a.ms);
  const totalMs = result.started && result.ended ? Math.max(0, Date.parse(result.ended) - Date.parse(result.started)) : null;
  const payload = {
    runId: result.runId,
    state: result.state,
    totalMs,
    slowThresholdMs: SLOW_TEST_THRESHOLD_MS,
    ...(result.windowsParallelism ? { windowsParallelism: result.windowsParallelism } : {}),
    ...(result.peakCommit ? { peakCommit: result.peakCommit } : {}),
    stages: stageSummaries,
    slowestBinaries: allBinaries.slice(0, 20),
    slowestTests: allTests.slice(0, 30),
    overThresholdCount: allTests.filter((item) => item.ms >= SLOW_TEST_THRESHOLD_MS).length,
  };
  try { save(join(runDir, "timings.json"), payload); } catch { /* timing report never blocks terminal save */ }
  return payload;
}

export async function formatRunTimings(runDir) {
  const timingsPath = join(runDir, "timings.json");
  const data = exists(timingsPath) ? readJson(timingsPath) : await writeRunTimings(runDir, readResults(runDir));
  const lines = [`TIMINGS ${data.runId ?? basename(runDir)} state=${data.state} total_ms=${data.totalMs ?? "unknown"} over_threshold=${data.overThresholdCount}`];
  const parallelismLine = formatWindowsParallelismLine(data.windowsParallelism);
  if (parallelismLine) lines.push(`  ${parallelismLine}`);
  const peakCommitLine = formatPeakCommitLine(data.peakCommit);
  if (peakCommitLine) lines.push(`  ${peakCommitLine}`);
  for (const stage of data.stages ?? []) {
    const peak = Number.isSafeInteger(stage.memory?.peakJobCommitBytes) && stage.memory.peakJobCommitBytes >= 0
      ? ` peak_commit=${(stage.memory.peakJobCommitBytes / (1024 * 1024)).toFixed(1)}MiB` : "";
    lines.push(`  stage ${stage.name}: ${stage.state} ${stage.ms === null ? "unrun" : `${(stage.ms / 1000).toFixed(2)}s`}${stage.executed !== null ? ` executed=${stage.executed}` : ""}${peak}`);
  }
  if (data.slowestBinaries?.length) {
    lines.push("Slowest Rust binaries:");
    for (const bin of data.slowestBinaries.slice(0, 10)) {
      lines.push(`  ${(bin.ms / 1000).toFixed(2).padStart(7)}s | ${bin.stage} | ${bin.target}`);
    }
  }
  if (data.stages?.some(({ name, ms }) => (name === "rust" || name === "rust-scale") && ms !== null)) {
    lines.push("Rust libtest has incomplete per-test timing. Slow-test warnings are lower bounds (>=).");
  }
  if (data.slowestTests?.length) {
    lines.push(`Slowest individual tests with timing data (threshold ${(data.slowThresholdMs / 1000).toFixed(0)}s):`);
    for (const item of data.slowestTests.slice(0, 20)) {
      lines.push(`  ${item.atLeast ? ">=" : "  "}${(item.ms / 1000).toFixed(2).padStart(6)}s | ${item.stage} | ${item.name}`);
    }
  } else {
    lines.push("No individual test timings were available in the retained logs.");
  }
  return `${lines.join("\n")}\n`;
}

// One line per stage in stage order, then the overall line. Printed once, by
// the process that executed the stages, as the end of its stdout.
export function machineRecord(request, result) {
  const stages = result.stages ?? [];
  if (!recordToken.test(result.runId ?? "") || stages.some(({ name }) => !recordToken.test(name))) return "";
  const prefix = `test-launcher/v1 run=${result.runId}`;
  const described = stages.map((entry, index) => {
    const planned = request.stages?.[index] ?? {};
    const kind = stageKinds.has(planned.kind) ? planned.kind : "other";
    const signalled = entry.signal !== undefined && entry.signal !== null;
    const state = entry.state === "passed" ? "passed" : entry.state === "unrun" ? "skipped"
      : signalled ? "interrupted" : "failed";
    const exited = Number.isInteger(entry.code) && !entry.error && !signalled;
    let line = `${prefix} stage=${entry.name} kind=${kind} state=${state} exit=${exited ? entry.code : "none"}`;
    if (kind === "test") {
      const tests = entry.tests ?? { executed: "unknown", why: exited || signalled ? "no-summary" : "not-run", runners: 0, filteredOut: 0 };
      const filtered = planned.selects === true || tests.filteredOut > 0
        || (typeof planned.command === "string" && Array.isArray(planned.args) && selectsTests(planned.command, planned.args));
      line += ` executed=${tests.executed}`;
      if (tests.executed !== "unknown") line += ` passed=${tests.passed} failed=${tests.failed} ignored=${tests.ignored}`;
      else line += ` why=${recordToken.test(tests.why ?? "") ? tests.why : "no-summary"}`;
      line += ` runners=${tests.runners} filtered=${filtered ? "yes" : "no"}`;
    }
    return { state, line };
  });
  const interrupted = result.interrupted === true || described.some(({ state }) => state === "interrupted");
  const passed = !interrupted && result.state === "passed" && described.every(({ state }) => state === "passed")
    && (request.input !== "commit" || result.input?.eligible === true);
  const overall = interrupted ? "interrupted" : passed ? "passed" : "failed";
  const recorded = recordToken.test(result.reason ?? "") ? result.reason : undefined;
  const reason = result.reason === "stopped" ? "stopped" : interrupted ? "stage-interrupted"
    : recorded ?? (stages.some(({ error }) => error) ? "spawn-failed"
      : described.some(({ state }) => state === "failed") ? "stage-failed" : "launcher-error");
  return [...described.map(({ line }) => line),
    `${prefix} overall=${overall} scope=${request.full ? "full" : "focused"} stages=${stages.length}${passed ? "" : ` reason=${reason}`}`,
  ].join("\n").concat("\n");
}

// The file-system calls executable makes; tests replace them.
export const fileProbes = { stat: statSync, lstat: lstatSync, access: accessSync };

// A Windows app execution alias, such as a Store-installed pwsh.exe under
// WindowsApps, is a reparse point that stat refuses with EACCES although the
// entry is present and starting it works. Only that case counts as a file
// stat could not read; every other stat failure stands.
function isFile(candidate, platform, probes) {
  try {
    return probes.stat(candidate).isFile();
  } catch (error) {
    if (platform !== "win32" || error.code !== "EACCES") throw error;
    let alias = false;
    try { alias = probes.lstat(candidate).isSymbolicLink(); } catch { /* the stat refusal is the diagnostic */ }
    if (alias) return true;
    throw error;
  }
}

// Each lookup probes the file system once per candidate; one that returns
// after ten seconds, as on a slow PATH entry, is named as it returns.
export function executable(command, cwd, env, options = {}) {
  return namedIfSlow("executable lookup", () => findExecutable(command, cwd, env, options));
}
function findExecutable(command, cwd, env, { platform = process.platform, probes = fileProbes } = {}) {
  let lastError;
  const path = Object.entries(env).find(([key]) => key.toLowerCase() === "path")?.[1] ?? "";
  const bases = /[\\/]/u.test(command) || isAbsolute(command)
    ? [resolve(cwd, command)] : path.split(delimiter).map((part) => {
      if (platform === "win32" && part.startsWith('"') && part.endsWith('"')) part = part.slice(1, -1);
      return resolve(cwd, part, command);
    });
  // .cmd/.bat require a shell: callers must name that shell explicitly.
  for (const base of bases) {
    for (const candidate of platform === "win32" ? [base, `${base}.exe`] : [base]) {
      try {
        if (platform === "win32" && !/\.exe$/iu.test(candidate)) continue;
        if (!isFile(candidate, platform, probes)) continue;
        probes.access(candidate, platform === "win32" ? constants.F_OK : constants.X_OK);
        return candidate;
      } catch (error) {
        if (error.code !== "ENOENT") lastError = error;
      }
    }
  }
  throw new Error(`executable not found: ${command}${lastError ? `; last error: ${lastError.message}` : ""}; check PATH or supply the shell explicitly`);
}

// Where Windows keeps its own PowerShell. Never a copy found by name, which
// could be one in the working directory or earlier on PATH.
function systemPowerShell(env) {
  const root = Object.entries(env).find(([key]) => key.toLowerCase() === "systemroot")?.[1];
  return root && isAbsolute(root) ? join(root, "System32", "WindowsPowerShell", "v1.0", "powershell.exe") : null;
}

// How long one identity query may take. A run whose executor could not ask
// records that, and recover then treats it as a record without a creation
// time, so a short bound costs nothing but that.
const identityQueryMs = operationMinimumMs;

// Where macOS keeps ps.
const systemPs = "/bin/ps";
const identityScratchKey = `identity-${randomUUID()}`;

// The system calls processIdentity makes; tests replace them.
export const systemProbes = {
  powershell(script, env = process.env, { root = repository, key = identityScratchKey, timeout } = {}) {
    const executable = systemPowerShell(env);
    if (!executable) return { error: new Error("SystemRoot names no Windows directory") };
    let childEnv;
    try { childEnv = powerShellEnvironment(root, key, env); }
    catch (error) { return { error }; }
    const effectiveTimeout = timeout === null ? undefined : (timeout ?? identityQueryMs);
    return spawnSync(executable, ["-NoProfile", "-NonInteractive", "-Command", script],
      { encoding: "utf8", windowsHide: true, ...(effectiveTimeout !== undefined ? { timeout: effectiveTimeout } : {}), env: childEnv });
  },
  // Write-free Windows PowerShell probe for read-only inspection: redirects
  // module cache to NUL and disables module-path discovery so no scratch
  // directory or cache file is created on disk, even on a read-only checkout.
  readOnlyPowerShell(script, env = process.env, { timeout } = {}) {
    const executable = systemPowerShell(env);
    if (!executable) return { error: new Error("SystemRoot names no Windows directory") };
    const childEnv = { ...env };
    for (const name of Object.keys(childEnv)) {
      const upper = name.toUpperCase();
      if (upper === "PSMODULEANALYSISCACHEPATH" || upper === "PSMODULEPATH") delete childEnv[name];
    }
    childEnv.PSModuleAnalysisCachePath = "NUL";
    childEnv.PSModulePath = "";
    const effectiveTimeout = timeout === null ? undefined : (timeout ?? identityQueryMs);
    return spawnSync(executable, ["-NoProfile", "-NonInteractive", "-Command", script],
      { encoding: "utf8", windowsHide: true, ...(effectiveTimeout !== undefined ? { timeout: effectiveTimeout } : {}), env: childEnv });
  },
  // Signal 0 only asks whether the process exists; nothing is sent to it.
  exists(pid) {
    try { process.kill(pid, 0); return "exists"; }
    catch (error) { return error.code === "ESRCH" ? "absent" : error.code === "EPERM" ? "exists" : error.code ?? "error"; }
  },
  procStat: (pid) => readFileSync(`/proc/${pid}/stat`, "utf8"),
  // The system's own ps, never one found on PATH, in one clock and one
  // language, so that every query gives a process the same start text.
  ps(pid, { timeout } = {}) {
    const effectiveTimeout = timeout === null ? undefined : (timeout ?? identityQueryMs);
    return existsSync(systemPs)
      ? spawnSync(systemPs, ["-o", "lstart=", "-p", String(pid)],
        { encoding: "utf8", ...(effectiveTimeout !== undefined ? { timeout: effectiveTimeout } : {}), env: { ...process.env, TZ: "UTC", LC_ALL: "C" } })
      : { error: new Error(`${systemPs} is not present`) };
  },
};

// Where a process id belongs: its system and, on Linux, its process
// namespace. An id means nothing to a query made from another, such as WSL
// asking about a Windows process or a host about a container's.
export function processHost() {
  let pidNamespace = null;
  if (process.platform === "linux") {
    try { pidNamespace = namedIfSlow("process host lookup", () => readlinkSync("/proc/self/ns/pid")); } catch { pidNamespace = null; }
  }
  return { platform: process.platform, hostname: hostname(), pidNamespace };
}

const sameHost = (a, b) => a.platform === b.platform && a.hostname === b.hostname && a.pidNamespace === b.pidNamespace;
const describeHost = ({ platform, hostname: name, pidNamespace }) =>
  `${platform} on ${name}${pidNamespace ? ` in ${pidNamespace}` : ""}`;
const wellFormedHost = (host) => host !== null && typeof host === "object" && typeof host.platform === "string"
  && typeof host.hostname === "string" && (host.pidNamespace === null || typeof host.pidNamespace === "string");

// The creation-time family each platform's query gives.
const createdFamilies = { win32: "win32", linux: "linux", darwin: "ps" };

// The form each platform's creation time takes; any other is not an identity.
const createdForms = { win32: /^win32:\d+$/u, linux: /^linux:\d+$/u, ps: /^ps:[!-~]+(?: [!-~]+)*$/u };
export const wellFormedCreated = (created) => {
  if (typeof created !== "string") return false;
  const family = created.split(":", 1)[0];
  return Object.hasOwn(createdForms, family) && createdForms[family].test(created);
};

// WMI's creation time, `yyyyMMddHHmmss.ffffff` in local time followed by its
// offset from UTC in minutes, as a UTC FILETIME: 100 ns since 1601, here to
// the microsecond. The arithmetic uses the offset WMI wrote, so no time-zone
// rule is applied a second time. Anything else is null.
export function wmiFileTime(text) {
  const parts = /^(\d{4})(\d{2})(\d{2})(\d{2})(\d{2})(\d{2})\.(\d{6})([+-]\d{3})$/u.exec(text);
  if (!parts) return null;
  const [year, month, day, hour, minute, second] = parts.slice(1, 7).map(Number);
  const local = Date.UTC(year, month - 1, day, hour, minute, second);
  const back = new Date(local);
  if (back.getUTCFullYear() !== year || back.getUTCMonth() !== month - 1 || back.getUTCDate() !== day
    || back.getUTCHours() !== hour || back.getUTCMinutes() !== minute || back.getUTCSeconds() !== second) {
    return null;
  }
  const utcMilliseconds = BigInt(local) - BigInt(Number(parts[8])) * 60_000n;
  return (utcMilliseconds + 11_644_473_600_000n) * 10_000n + BigInt(parts[7]) * 10n;
}

// Whether a creation time the system gave now is the recorded one. A coarse
// answer, which Windows gives only to the microsecond for a process the query
// may not open, is the recorded time cut to a whole microsecond.
export function sameCreation(recorded, found) {
  if (found.created === recorded) return true;
  if (!found.coarse || !wellFormedCreated(recorded) || !/^win32:\d+$/u.test(recorded)
    || !/^win32:\d+$/u.test(found.created)) {
    return false;
  }
  const exact = BigInt(recorded.slice(6));
  const coarse = BigInt(found.created.slice(6));
  return coarse <= exact && exact < coarse + 10n;
}

// The operating system's word on one process: alive, with a creation time
// that tells it from a later process given the same id; gone, only when the
// system says no such process exists; or unknown when the query cannot say.
// It only asks: it never opens, waits on or signals the process.
// One process identity query is one operation on every platform, its probes
// and the reading of their answer included: named once after ten seconds.
export function processIdentity(pid, options = {}) {
  return warnWhileBlocking("process identity query", () => queryProcessIdentity(pid, options));
}
function queryProcessIdentity(pid, { platform = process.platform, probes = systemProbes, env,
  root = repository, cacheKey = identityScratchKey } = {}) {
  const gone = { state: "gone" };
  const unknown = (why) => ({ state: "unknown", why });
  const failed = (query) => query.error ? query.error.message
    : query.signal ? `stopped by ${query.signal}` : `exit ${query.status}${query.stderr?.trim() ? `: ${query.stderr.trim().slice(0, 200)}` : ""}`;
  if (!Number.isSafeInteger(pid) || pid <= 0) return unknown("malformed process id");
  if (platform === "win32") {
    // An exited process some handle still keeps is gone. The getters are
    // called as methods, since PowerShell turns a property's failure into
    // nothing. A process the query may not open, such as a system service
    // that took a dead launcher's id, is asked of WMI through .NET, with no
    // module loaded by name: WMI knows every running process and gives its
    // creation time to the microsecond, as local time with its offset.
    const script = `$ErrorActionPreference = 'Stop'
$PSModuleAutoloadingPreference = 'None'
try { $p = [System.Diagnostics.Process]::GetProcessById(${pid}) } catch [System.ArgumentException] { 'gone'; exit 0 }
try { if ($p.get_HasExited()) { 'gone' } else { 'alive ' + $p.get_StartTime().ToFileTimeUtc() } }
catch {
  try {
    $found = @(([System.Management.ManagementObjectSearcher]::new('SELECT CreationDate FROM Win32_Process WHERE ProcessId = ${pid}')).Get())
    if ($found.Count -eq 0) { 'gone' } else { 'coarse ' + $found[0]['CreationDate'] }
  } catch { 'unknown ' + $_.Exception.GetType().Name }
}`;
    const query = probes.powershell(script, env, { root, key: cacheKey });
    if (query.error || query.signal || query.status !== 0) return unknown(`process query failed: ${failed(query)}`);
    const answer = query.stdout.trim();
    if (answer === "gone") return gone;
    const alive = /^alive (\d+)$/u.exec(answer);
    if (alive) return { state: "alive", created: `win32:${alive[1]}` };
    const coarse = /^coarse (\S+)$/u.exec(answer);
    const fileTime = coarse ? wmiFileTime(coarse[1]) : null;
    if (fileTime !== null) return { state: "alive", created: `win32:${fileTime}`, coarse: true };
    return unknown(answer.startsWith("unknown ") ? answer.slice(8) : "unreadable process query");
  }
  const presence = probes.exists(pid);
  if (presence === "absent") return gone;
  if (presence !== "exists") return unknown(`cannot ask whether process ${pid} exists: ${presence}`);
  if (platform === "linux") {
    let stat;
    // The process exists, so a status that cannot be read, as under a
    // hidden /proc, says nothing of its end.
    try { stat = probes.procStat(pid); }
    catch (error) { return unknown(`its status cannot be read: ${error.code ?? error.message}`); }
    // The fields after the command name: state first, start time twentieth.
    const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
    if (fields[0] === "Z" || fields[0] === "X") return gone;
    return /^\d+$/u.test(fields[19] ?? "") ? { state: "alive", created: `linux:${fields[19]}` }
      : unknown("unreadable process start time");
  }
  // Only macOS keeps a process's start as a wall-clock time. Other kernels
  // report it from uptime, so a clock step moves it and a living process
  // would read as a later one: there a process that exists is unknown.
  if (platform !== "darwin") return unknown("this system's start times move with its clock");
  const query = probes.ps(pid);
  if (query.error || query.signal || query.status !== 0) return unknown(`process query failed: ${failed(query)}`);
  const started = query.stdout.trim().replace(/\s+/gu, " ");
  return started ? { state: "alive", created: `ps:${started}` } : unknown("unreadable process start time");
}

// Resolve the name only for the refusal message. Native spawn remains
// responsible for choosing Git, including relative PATH and link traversal.
function gitPathForRefusal(root, env) {
  const windows = process.platform === "win32";
  const pathKey = windows ? Object.keys(env).sort().find((key) => key.toUpperCase() === "PATH") : "PATH";
  const suppliedPath = pathKey === undefined ? undefined : env[pathKey];
  const path = suppliedPath ?? (windows ? process.env.PATH ?? "" : "/usr/bin:/bin");
  const directories = windows
    ? (path.match(/(?:^|;)(?:"[^"]*"|'[^']*'|[^;]+)/gu) ?? [])
      .map((entry) => entry.replace(/^;?["']?|["']$/gu, ""))
    : path.split(delimiter);
  if (windows && !Object.hasOwn(process.env, "NoDefaultCurrentDirectoryInExePath")) directories.unshift(root);
  for (const directory of directories) {
    // On POSIX follow links before interpreting ".." in a PATH entry.
    const base = windows ? resolve(root, directory)
      : isAbsolute(directory) ? directory : directory ? `${root}/${directory}` : root;
    for (const name of windows ? ["git.com", "git.exe"] : ["git"]) {
      const candidate = windows ? join(base, name) : `${base}/${name}`;
      try {
        if (!statSync(candidate).isFile()) continue;
        if (!windows) accessSync(candidate, constants.X_OK);
        return windows ? candidate : realpathSync.native(candidate);
      } catch { /* continue searching */ }
    }
  }
}

export async function createRun({ root = repository, stages, notifyTo, requiredBinaryEnv = [], full = false, detached = false,
  item, nextTransition, input: runInput, requestMessageId, selectInput = false, commitInputStatus = captureCommitInputStatus }, env = process.env, registrationOptions = {}) {
  if (runInput !== undefined && runInput !== "commit") throw usageFailure("unsupported run input; use --input commit");
  try { validateRequestMessageSelection({ requestMessageId }); }
  catch (error) { throw usageFailure(error.message); }
  validateLaunchMetadata({ item, nextTransition });
  const everyMs = heartbeatEveryMs(env);
  let selectionError;
  let sourceBinary;
  try { sourceBinary = sourceBinaryPath(env); }
  catch (error) { selectionError = error; }
  const sourceEnv = sourceBinary ? { ...env, ENGRAM_SOURCE_BINARY: sourceBinary } : env;
  let selectedSource;
  if (selectInput && !selectionError) {
    try {
      selectedSource = await commitInputStatus(root, sourceEnv);
      runInput = selectDefaultInput(root, sourceEnv, selectedSource);
    }
    catch (error) {
      selectionError = error;
    }
  }
  const directoryEnv = isolatedGitEnvironment(env);
  // The caller's discovery ceiling bounds where artifacts may be allocated.
  // It does not redirect Git and is not part of the owner's input measurement.
  if (env.GIT_CEILING_DIRECTORIES !== undefined) directoryEnv.GIT_CEILING_DIRECTORIES = env.GIT_CEILING_DIRECTORIES;
  const lookupEnv = runInput === "commit" || selectInput ? directoryEnv : undefined;
  // A Git subprocess can be slow on a busy host; name it once after ten seconds.
  const git = warnWhileBlocking("run directory lookup", () => spawnSync("git",
    ["rev-parse", "--path-format=absolute", "--git-path", "review-runs"],
    { cwd: root, encoding: "utf8", windowsHide: true, env: lookupEnv }));
  if (git.error || git.status !== 0) throw usageFailure(
    "git-run-directory-unavailable; run the launcher from a repository worktree with Git available");
  const runHome = git.stdout.trim();
  if (!isAbsolute(runHome)) {
    const gitExecutable = namedIfSlow("Git executable lookup", () => gitPathForRefusal(root, lookupEnv ?? process.env));
    throw usageFailure(`git-run-directory-relative; Git 2.31 or newer is required; resolved Git: ${gitExecutable === undefined ? "unavailable" : quote(gitExecutable)}`);
  }
  const runId = `test-${randomUUID()}`;
  const runDir = join(runHome, runId);
  namedIfSlow("run directory creation", () => mkdirSync(runDir, { recursive: true, mode: 0o700 }));
  const request = { runId, root: resolve(root), stages, notifyTo, requiredBinaryEnv, full, detached,
    ...(sourceBinary ? { sourceBinary } : {}),
    creatorPid: process.pid, owner: env.TERMAL_SESSION_ID ?? null, started: new Date().toISOString(),
    ...(runInput !== undefined ? { input: runInput } : {}),
    ...(requestMessageId !== undefined ? { requestMessageId } : {}),
    ...(full && detached && process.platform === "win32" ? { stopProtocol } : {}),
    ...(detached && ["darwin", "linux"].includes(process.platform) ? { stopProtocol: posixStopProtocol } : {}),
    ...(item !== undefined ? { item } : {}), ...(nextTransition !== undefined ? { nextTransition: { ...nextTransition } } : {}) };
  // A worker that never starts leaves this first heartbeat to go stale.
  const initial = { runId, state: "running", started: request.started,
    ...(requestMessageId !== undefined ? { requestMessageId } : {}),
    heartbeat: { at: request.started, everyMs }, limitations: sourceIdLimitations(),
    stages: (stages ?? []).map(({ name }) => ({ name, state: "unrun", cwd: request.root })) };
  save(join(runDir, "results.json"), initial);
  // Register before publishing the admitted input. Implicit selection reuses
  // its existing capture, and the worker checks it again before stages run.
  const registrationHeartbeat = startHeartbeat(join(runDir, "results.json"), initial, everyMs);
  try {
    save(join(runDir, "request.json"), request);
    request.registration = await registerTestRun(request, runDir, env, registrationOptions);
    initial.registration = request.registration;
    initial.heartbeat.at = new Date().toISOString();
    save(join(runDir, "results.json"), initial);
  } finally { clearInterval(registrationHeartbeat); }
  if (requestMessageId !== undefined && !registrationConfirmed(request.registration)) {
    Object.assign(initial, { state: "failed", exitCode: 1, reason: "request-selection-unconfirmed",
      ended: new Date().toISOString(), error: `selected request requires confirmed host registration (${request.registration?.reason ?? "unavailable"}); no stage ran` });
    save(join(runDir, "results.json"), initial);
    publishLaunchRequest(runDir, request);
    return runDir;
  }
  try {
    if (selectionError) throw selectionError;
    const sourceBefore = selectedSource ?? await commitInputStatus(root, sourceEnv);
    const committed = request.input === "commit";
    if (committed) {
      if (!commitInputStatusClean(sourceBefore)) {
        const result = readJson(join(runDir, "results.json"));
        Object.assign(result, { state: "failed", exitCode: 1, reason: "input-not-clean", ended: new Date().toISOString(),
          error: `committed-input run refused: checkout is not clean (${commitInputNotCleanReason(sourceBefore)}); no stage ran`,
          input: { kind: "commit", cleanBefore: false, dirtyPaths: sourceBefore.entries } });
        save(join(runDir, "results.json"), result);
        publishLaunchRequest(runDir, request);
        return runDir;
      }
    }
    request.sourceId = sourceBefore.sourceId;
    if (committed) {
      // Keep the established artifact fields as projections of the admitted source_id.
      const { commit, tree } = request.sourceId;
      Object.assign(request, { commit, tree });
      const result = readJson(join(runDir, "results.json"));
      result.input = { kind: "commit", commit, tree, cleanBefore: true };
      save(join(runDir, "results.json"), result);
    }
    encodeRunRecord(request, "request.json");
    save(join(runDir, "input.json"), { root: sourceBefore.root, sourceId: sourceBefore.sourceId });
    // The capture blocks the event loop; beat once it returns.
    const created = readJson(join(runDir, "results.json"));
    created.sourceIdBefore = sourceBefore.sourceId;
    created.heartbeat.at = new Date().toISOString();
    save(join(runDir, "results.json"), created);
  } catch (error) {
    if (error.artifactLimit) request.sourceId = null;
    const result = readJson(join(runDir, "results.json"));
    if (error.artifactLimit) unavailableResultInput(result, error);
    Object.assign(result, { state: "failed", exitCode: 1, reason: "input-capture-failed",
      ended: new Date().toISOString(), error: error.message });
    save(join(runDir, "results.json"), result);
    try { publishLaunchRequest(runDir, request); }
    catch (publicationError) {
      throw Object.assign(usageFailure("request-publication-failed"), { runDir, cause: publicationError });
    }
    throw Object.assign(new Error(`input capture failed; results: ${join(runDir, "results.json")}`, { cause: error }),
      { reason: "input-capture-failed", runDir });
  }
  // The launcher publishes this once, before worker admission. This is not
  // filesystem protection against another process writing the run directory.
  try { publishLaunchRequest(runDir, request); }
  catch (error) {
    try {
      const result = readJson(join(runDir, "results.json"));
      Object.assign(result, { state: "failed", exitCode: 1, reason: "request-publication-failed",
        ended: new Date().toISOString(), error: error.message });
      save(join(runDir, "results.json"), result);
    }
    catch { /* the locator survives even if the filesystem refuses this save */ }
    throw Object.assign(usageFailure("request-publication-failed"), { runDir, cause: error });
  }
  return runDir;
}

export async function runCommand(command, args, { cwd, env, log }) {
  const fd = namedIfSlow("command log creation", () => openSync(log, "wx", 0o600));
  try {
    return await new Promise((done) => {
      let error;
      let child;
      // Creating the process is synchronous and can block on a cold load.
      try { child = namedIfSlow("command start", () => spawn(command, args, { cwd, env, windowsHide: true, stdio: ["ignore", fd, fd] })); }
      catch (failure) { throw because("spawn-failed", failure); }
      child.on("error", (value) => { error = value.message; });
      child.on("close", (code, signal) => done({ code, signal, ...(error ? { error } : {}) }));
    });
  } finally { closeSync(fd); }
}

// Inspect logs once AFTER close, never tail them. Bound memory even for a single
// enormous line; keep the full bytes on disk. Filtering never determines success.
export async function diagnostics(log, failed) {
  // A log that cannot be read gives no excerpt, only that note; the stage
  // keeps its exit and the run goes on.
  try { return await readDiagnostics(log, failed); }
  catch (error) { return { text: `[the log could not be read: ${error.code ?? "error"}]\n`, truncated: false }; }
}

async function readDiagnostics(log, failed) {
  let selected = "", errors = "", tail = "", pending = "", matchingBytes = 0, longLine = false;
  let continuation = false;
  let context = 0, errorContext = false;
  const accept = (line) => {
    const clean = line.replace(/\x1b\[[0-9;]*[A-Za-z]/gu, "");
    if (/^\s*(?:ok\s+\d+\b|# Subtest:|test\s+.*\.\.\.\s+ok\b|test result: ok\.|[✔✓])/u.test(clean)) {
      // Concurrent runners can interleave passing rows with failure details.
      // Suppress that row without terminating the bounded diagnostic context.
      return;
    }
    tail = `${tail}${clean}\n`.slice(-diagnosticLimit);
    const nodeWarning = /^\s*(?:#\s*)?\(node:\d+\)\s+(?:\[[^\]\r\n]+\]\s+)?[A-Za-z]*Warning:/u.test(clean);
    const warning = nodeWarning || /\bwarning(?:\b|\[)/iu.test(clean);
    const failure = !nodeWarning && !/^\s*(?:#\s*)?warning(?:\b|\[)/iu.test(clean)
      && /\berror(?:\b|\[)|^\s*(?:test .*\.\.\. FAILED|test result: FAILED|FAIL\s|not ok\b|✖|failures:|thread .*panicked|Caused by:)/iu.test(clean);
    if (warning || failure) { context = 5; errorContext = failure; }
    if (context > 0) {
      const text = `${clean}\n`;
      matchingBytes += text.length;
      if (failed && errorContext) errors += text.slice(0, Math.max(0, diagnosticLimit - errors.length));
      else selected += text.slice(0, Math.max(0, diagnosticLimit - selected.length));
      context -= 1;
    }
  };
  for await (const chunk of createReadStream(log, { encoding: "utf8", highWaterMark: 8192 })) {
    pending += chunk;
    let end;
    while ((end = pending.indexOf("\n")) >= 0) {
      if (!continuation) accept(pending.slice(0, end));
      continuation = false;
      pending = pending.slice(end + 1);
    }
    if (pending.length > 16384) {
      // Retain one bounded prefix per logical line. Never reinterpret a later
      // fragment as a passing-test header or a new failure/context line.
      if (!continuation) accept(pending.slice(0, 16384));
      pending = ""; continuation = true; longLine = true;
    }
  }
  if (pending && !continuation) accept(pending);
  selected = (errors + selected).slice(0, diagnosticLimit);
  const fallback = failed && !selected;
  return { text: selected || (fallback ? tail : ""),
    truncated: longLine || matchingBytes > diagnosticLimit || (fallback && statSync(log).size > diagnosticLimit),
    ...(fallback ? { fallback: "no recognized diagnostic; bounded failure tail" } : {}) };
}

// Read Cargo's JSON diagnostics after close. Count occurrences (including cached
// or repeated target diagnostics), with bounded samples and the complete raw log.
// Reporting never changes the process exit or the stage's pass/fail result.
export async function clippyWarnings(log) {
  const report = { warningCount: 0, findings: [], truncated: false, complete: true };
  let pending = "", continuation = false, finished = false;
  const accept = (line) => {
    if (!line.trimStart().startsWith("{")) return;
    let value;
    try { value = JSON.parse(line); }
    catch { report.complete = false; return; }
    if (value.reason === "build-finished") finished = value.success === true;
    const diagnostic = value.message;
    if (value.reason !== "compiler-message" || diagnostic?.level !== "warning") return;
    report.warningCount += 1;
    const bounded = (text, limit) => {
      if (typeof text !== "string") return null;
      if (text.length > limit) report.truncated = true;
      return text.slice(0, limit);
    };
    const spans = Array.isArray(diagnostic.spans) ? diagnostic.spans.filter((span) => span?.is_primary === true) : [];
    if (spans.length > 4) report.truncated = true;
    const position = (number) => Number.isSafeInteger(number) && number > 0 ? number : null;
    const finding = { code: bounded(diagnostic.code?.code, 128), message: bounded(diagnostic.message, 512),
      locations: spans.slice(0, 4).map((span) => ({ file: bounded(span.file_name, 512),
        line: position(span.line_start), column: position(span.column_start) })) };
    if (Buffer.byteLength(JSON.stringify([...report.findings, finding])) <= diagnosticLimit) report.findings.push(finding);
    else report.truncated = true;
  };
  try {
    for await (const chunk of createReadStream(log, { encoding: "utf8", highWaterMark: 8192 })) {
      pending += chunk;
      let end;
      while ((end = pending.indexOf("\n")) >= 0) {
        if (!continuation) accept(pending.slice(0, end));
        continuation = false;
        pending = pending.slice(end + 1);
      }
      // Do not reinterpret the tail of a single enormous JSON record as a new
      // diagnostic. Explicitly disclose that its count could not be recovered.
      if (pending.length > 1_048_576) {
        pending = ""; continuation = true; report.complete = false; report.truncated = true;
      }
    }
    if (pending && !continuation) accept(pending);
  } catch { report.complete = false; }
  report.complete &&= finished;
  return report;
}

export function commitInputStatusClean(status) {
  return status.status === "clean";
}

function commitInputNotCleanReason(status) {
  return status.status === "not_clean" ? "dirty paths" : "owner did not report clean input";
}

export function commitInputEligible(result) {
  return result.input?.outcome === "clean" && result.state === "passed"
    && sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter);
}

function validateNotification(request, env) {
  if (!request.notifyTo) throw usageFailure("no notification target recorded");
  if (!request.owner || env.TERMAL_SESSION_ID !== request.owner) throw usageFailure("TERMAL_SESSION_ID must match the sender recorded at run creation (asserted context, not authentication)");
  if (request.notifyTo === request.owner) throw usageFailure("self-send is not supported; use --detach without --notify for the host's own-run completion wait");
  if (!env.TERMAL_CLI || !isAbsolute(env.TERMAL_CLI)) throw usageFailure("TERMAL_CLI must name the inherited absolute executable");
  try { return executable(env.TERMAL_CLI, request.root, env); }
  catch { throw usageFailure("notification-cli-unavailable"); }
}

// A stage is the caller's workload: nothing stops it for its time. Still
// running after ten seconds, it is named once on stderr, and its outcome
// passes through unchanged. The launcher's own steps inside it, such as its
// cleanup confirmation, keep their own names.
export async function runStage(run, options) {
  const settled = warnWhileRunning("stage run", options);
  try { return await run(); }
  finally { settled(); }
}

export async function executeRun(runDir, env = process.env, ready = () => {}, { stopLockAcquireMs, posixGroupExitTimeoutMs, posixHelperCloseTimeoutMs } = {}) {
  // Exclusive admission: an interrupted run is not a retryable test command.
  // A losing invocation must not overwrite the admitted owner's results.
  try { namedIfSlow("execution lock", () => closeSync(openSync(join(runDir, "execution.lock"), "wx", 0o600))); }
  catch (error) {
    throw because(error.code === "EEXIST" ? "execution-lock-held" : "execution-admission-failed", error);
  }
  let request, heartbeat, control;
  let result = { runId: basename(runDir), started: null, stages: [], limitations: sourceIdLimitations() };
  const resultPath = join(runDir, "results.json");
  let cleanupUnconfirmed = false, windowsStopCommand;
  const commandRun = async (binary, args, entry, kind) => {
    control?.check();
    const { log } = entry;
    const windowsJob = control && request.stopProtocol === stopProtocol;
    const retainCleanup = (cleanup, memory) => {
      entry.cleanup = cleanup;
      if (memory) entry.memory = memory;
      windowsStopCommand = { kind, entry };
    };
    let outcome;
    try {
      if (control && request.stopProtocol === posixStopProtocol) {
        outcome = await runPosixCommand(binary, args, {
          cwd: request.root,
          env: childEnv,
          log,
          runDir,
          control,
          ...(posixGroupExitTimeoutMs !== undefined ? { groupExitTimeoutMs: posixGroupExitTimeoutMs } : {}),
          ...(posixHelperCloseTimeoutMs !== undefined ? { helperCloseTimeoutMs: posixHelperCloseTimeoutMs } : {}),
        });
      } else {
        outcome = control
          ? await runJobCommand(binary, args, { cwd: request.root, env: childEnv, log, runDir, control,
            powerShell: executable(systemPowerShell(childEnv), request.root, childEnv) })
          : await runCommand(binary, args, { cwd: request.root, env: childEnv, log });
      }
    } catch (error) {
      if (error.cleanupUnconfirmed === true) {
        cleanupUnconfirmed = true;
        if (windowsJob) {
          retainCleanup(error.cleanup, error.memory);
          if (error.memory) recordPeakCommit(result, kind, entry.name, error.memory);
        }
      }
      else if (control && !error.reason) error.reason = "helper-start-failed";
      throw error;
    }
    if (outcome.cleanup) (result.processCleanup ??= []).push(outcome.cleanup);
    if (outcome.memory) recordPeakCommit(result, kind, entry.name, outcome.memory);
    if (outcome.error) outcome.error = boundedRunError(outcome.error, runDir);
    // A normal exit may race with a stop during supervisor teardown. Record
    // that command's normal result before checking for a between-command stop.
    if (windowsJob && !outcome.stopped) return outcome;
    try { control?.check(); }
    catch (error) {
      if (windowsJob && error.reason === "stopped") retainCleanup(outcome.cleanup, outcome.memory);
      throw error;
    }
    return outcome;
  };
  // Let Rustup read the repository's toolchain file, not an inherited override.
  let childEnv = { ...env };
  const clearedToolchainOverrides = [];
  for (const key of Object.keys(childEnv)) if (key.toUpperCase() === "RUSTUP_TOOLCHAIN") {
    clearedToolchainOverrides.push({ name: key, value: childEnv[key] });
    delete childEnv[key];
  }
  const probe = async (name, command, args) => {
    const log = join(runDir, `preflight-${name}.log`);
    const entry = { name, log, started: new Date().toISOString(), command: [command, ...args] };
    reserveCommandResult(result, entry, "preflight", result.preflight.length, runDir,
      { windowsJob: request.stopProtocol === stopProtocol });
    let outcome;
    // The launcher's own version probes are its setup: one operation, its
    // log, process start and wait included, named once.
    try { outcome = await asOneOperation("preflight command", () => commandRun(command, args, entry, "preflight")); }
    catch (error) {
      if (entry.cleanup) result.preflight.push(entry);
      if (["stopped", "helper-start-failed"].includes(error.reason)) throw error;
      throw because("preflight-failed", error);
    }
    const processing = warnWhileRunning("preflight log processing");
    let excerpt;
    try { excerpt = await diagnostics(log, outcome.code !== 0 || Boolean(outcome.error)); }
    finally { processing(); }
    result.preflight.push({ name, ...outcome, log, diagnostics: excerpt });
    save(resultPath, result);
    if (request.stopProtocol === stopProtocol) control.check();
    if (outcome.code !== 0 || outcome.error) throw because("preflight-failed", new Error(`${name} preflight failed (${outcome.error ?? outcome.code}); see ${log}`));
  };
  try {
    request = readJson(join(runDir, "request.json"));
    if (request.sourceBinary) childEnv.ENGRAM_SOURCE_BINARY = request.sourceBinary;
    // What the record says of each stage is what was read here, before any
    // stage ran: a stage can write to the run directory.
    const plan = { full: request.full === true, ...(request.input !== undefined ? { input: request.input } : {}),
      stages: (request.stages ?? []).map(({ kind, selects, command, args }) =>
      ({ kind, selects, command, args: Array.isArray(args) ? [...args] : args })) };
    result.started = request.started;
    result.stages = (request.stages ?? []).map(({ name }) => ({ name, state: "unrun", cwd: request.root }));
    const saved = readJson(resultPath);
    if (!saved || !Array.isArray(saved.stages)) throw new Error("invalid initial results: stages missing");
    result = saved;
    // A readable request can still expand beyond the result bound when its
    // plan joins the stage records. Refuse before adopting that expansion,
    // leaving the original unrun stages available for the terminal record.
    encodeRunRecord({ ...result, plan, ended: new Date().toISOString(), state: "failed", exitCode: 1,
      reason: "input-unverified", error: "\0".repeat(diagnosticLimit) }, "results.json");
    result.plan = plan;
    if (request.input !== undefined && request.input !== "commit") {
      throw because("input-changed", new Error("unsupported worker input; no stages run"));
    }
    if (result.state === "failed") { control?.close(); return result; }
    if ([stopProtocol, posixStopProtocol].includes(request.stopProtocol)) control = stopController(runDir, request);
    try { childEnv = powerShellEnvironment(request.root, basename(runDir), childEnv); }
    catch (error) { throw because(control ? "helper-start-failed" : "launcher-error", error); }
    // The cadence createRun recorded, held to the same bounds as the setting;
    // anything else falls back to this worker's own setting.
    const recorded = result.heartbeat?.everyMs;
    const everyMs = validHeartbeatEveryMs(recorded) ? recorded : heartbeatEveryMs(env);
    // Who executes the run, as recover later asks the system for it: the id
    // alone could by then name another process.
    const self = processIdentity(process.pid, { env: childEnv, root: request.root, cacheKey: basename(runDir) });
    const executor = self.state === "alive" && !self.coarse
      ? { pid: process.pid, created: self.created, host: processHost() }
      : { pid: process.pid, created: null, host: processHost(), unidentified: self.coarse
        ? "the system gave only a coarse creation time" : self.why ?? "the system did not report this process" };
    Object.assign(result, { pid: process.pid, owner: request.owner, preflight: [], clearedToolchainOverrides, executor,
      heartbeat: { at: new Date().toISOString(), everyMs } });
    save(resultPath, result);
    // The same timer covers a slow host confirmation and long stages.
    heartbeat = startHeartbeat(resultPath, result, everyMs);
    // The saved selection cannot be removed from request.json to regain the
    // ordinary unconfirmed-registration fallback. Use the existing frozen intent
    // and initial result, then recheck the same host GET before probes or stages.
    let admitted;
    try { admitted = readJson(join(runDir, "completion.request.json")); }
    catch { /* Guards below report a missing or unreadable admitted snapshot. */ }
    const selected = request.requestMessageId !== undefined || result.requestMessageId !== undefined
      || admitted?.requestMessageId !== undefined;
    let registeredRequest = request;
    if (selected) {
      if (!admitted || request.requestMessageId !== result.requestMessageId || request.requestMessageId !== admitted.requestMessageId
          || request.full !== admitted.full
          || request.registration?.requestIdentity !== admitted.registration?.requestIdentity
          || result.registration?.requestIdentity !== admitted.registration?.requestIdentity) {
        throw because("request-selection-changed", new Error("selected request differs from its admitted intent; no stage ran"));
      }
      registeredRequest = { ...request, registration: admitted.registration };
    }
    if (!admitted) {
      throw because("input-capture-failed", new Error("admitted source snapshot is missing or unreadable; no stage ran"));
    }
    if (request.sourceBinary !== admitted.sourceBinary
        || !sourceIdsEqual(request.sourceId, admitted.sourceId)) {
      throw because("input-capture-failed", new Error("source owner or identity differs from the admitted snapshot; no stage ran"));
    }
    if (request.detached === true || selected) {
      result.registration = await confirmDetachedRegistration(registeredRequest, runDir, env);
      result.heartbeat.at = new Date().toISOString();
      save(resultPath, result);
      if (selected && !registrationConfirmed(result.registration)) {
        throw because("request-selection-unconfirmed", new Error(`selected request confirmation failed (${result.registration?.reason ?? "unavailable"}); no stage ran`));
      }
    }
    // The execution lock makes this the sole wait creator. Confirmation can
    // downgrade registration; never install a wait from the stale launch copy.
    const ownWait = (admitted ?? request).detached === true && !(admitted ?? request).notifyTo;
    if (ownWait) {
      result.hostWait = await registerOwnRunWait({ ...registeredRequest, registration: result.registration }, runDir, env);
      save(resultPath, result);
      if (result.hostWait.state !== "registered") {
        throw because(result.hostWait.reason, new Error(`${result.hostWait.reason}; no stage ran; retain this run's results before recovery`));
      }
    }
    await ready();
    control?.check();
    const parallelism = resolveWindowsParallelism(childEnv, { stages: request.stages });
    childEnv = parallelism.env;
    if (parallelism.windowsParallelism) {
      result.windowsParallelism = parallelism.windowsParallelism;
      save(resultPath, result);
    }
    if (!Array.isArray(request.stages) || request.stages.length === 0) throw new Error("at least one stage is required");
    const names = new Set();
    for (const stage of request.stages) {
      if (!recordToken.test(stage.name) || names.has(stage.name)) throw new Error("stage names must be unique, of lowercase letters, digits and hyphens");
      names.add(stage.name);
      if (typeof stage.command !== "string" || !Array.isArray(stage.args) || !stage.args.every((arg) => typeof arg === "string")) throw new Error("stage must contain a command and string arguments");
      try { stage.command = executable(stage.command, request.root, childEnv); }
      catch (error) { throw because("preflight-failed", error); }
    }
    if (request.notifyTo) validateNotification(request, env);
    for (const name of request.requiredBinaryEnv) {
      if (!binaryEnvName.test(name)) throw new Error("invalid binary environment variable name");
      if (!env[name] || !isAbsolute(env[name])) throw because("preflight-failed", new Error(`required binary environment variable ${name} must be an absolute executable path`));
      let binary;
      try { binary = executable(env[name], request.root, childEnv); }
      catch (error) { throw because("preflight-failed", new Error(`${name}: ${error.message}`)); }
      await probe(name, binary, ["--version"]);
    }
    if (request.full) {
      // Probe toolchain components before the expensive suite, preserving diagnostics.
      for (const [index, args] of [["version", ["--version"]], ["fmt", ["fmt", "--version"]], ["clippy", ["clippy", "--version"]]]) {
        let cargo;
        try { cargo = executable("cargo", request.root, childEnv); }
        catch (error) { throw because("preflight-failed", error); }
        await probe(`cargo-${index}`, cargo, args);
      }
    }
    let sourceBefore;
    try { sourceBefore = captureCommitInputStatus(request.root, childEnv); }
    catch (error) { throw because("input-capture-failed", error); }
    result.sourceIdBefore = sourceBefore.sourceId;
    const comparisonBefore = compareSourceIds(request.sourceId, result.sourceIdBefore);
    if (comparisonBefore === "unknown") {
      throw because("input-unverified", new Error("source_id formats are incomparable before execution; no stages run"));
    }
    if (comparisonBefore === "mismatch") {
      throw because("input-changed", new Error("source_id changed before execution; no stages run\n"
        + sourceIdDifference(request.sourceId, sourceBefore.sourceId)));
    }
    if (request.input === "commit") {
      if (!commitInputStatusClean(sourceBefore)
          || result.input?.kind !== "commit" || result.input.cleanBefore !== true) {
        throw because("input-changed", new Error("committed-input worker has no matching clean commit; no stages run"));
      }
      const { commit, tree } = result.sourceIdBefore;
      result.input = { kind: "commit", commit, tree, cleanBefore: true };
    }
    // The capture blocked the timer; beat with this save.
    result.heartbeat.at = new Date().toISOString();
    save(resultPath, result);
    for (let index = 0; index < request.stages.length; index += 1) {
      const stage = request.stages[index];
      const entry = result.stages[index];
      if (stage.kind === "test") childEnv.ENGRAM_TEST_EPHEMERAL_IO ??= "1";
      const running = { ...entry, state: "running", cwd: request.root, started: new Date().toISOString(),
        command: [stage.command, ...stage.args], log: join(runDir, `${stage.name}.log`) };
      const clippyAdvisory = isClippyStage(stage);
      reserveCommandResult(result, running, "stages", index, runDir,
        { clippyAdvisory, windowsJob: request.stopProtocol === stopProtocol });
      // Publish the proposed state before changing the in-memory stage. A
      // refused pre-spawn save leaves this stage factually unrun.
      const pending = [...result.stages];
      pending[index] = running;
      save(resultPath, { ...result, stages: pending });
      Object.assign(entry, running);
      const outcome = await runStage(() => commandRun(stage.command, stage.args, entry, "stage"));
      Object.assign(entry, outcome, { ended: new Date().toISOString(), state: outcome.code === 0 && !outcome.error ? "passed" : "failed" });
      if (request.full && entry.state === "passed" && stage.name === "rust") {
        childEnv.ENGRAM_TEST_BINARY_READY = "1";
      }
      // Counting and excerpting read the whole log, which a verbose stage
      // can make long; that processing is named once after ten seconds.
      const processing = warnWhileRunning("stage log processing");
      try {
        if (stage.kind === "test") {
          entry.tests = await countTests(entry.log, { cargoFrames: cargoPhase(stage)
            || (runnerName(stage.command) === "cargo" && commandKind(stage.command, stage.args) === "test") });
          // Attribute known focused counts to the runner we started, never to
          // the shape of its output. Full gates keep their stage-kind contract.
          if (!request.full && entry.tests.executed !== "unknown"
            && runnerName(stage.command) === "node" && commandKind(stage.command, stage.args) === "test") {
            entry.tests.runner = "node-test";
          }
          // The one thing besides its exit that fails a stage: its runners'
          // own complete summaries counting failed tests.
          if (entry.state === "passed" && entry.tests.failures > 0) {
            entry.state = "failed";
            entry.reported = `the runners' summaries count ${entry.tests.failures} failed tests and the command exited 0`;
          }
        }
        entry.diagnostics = await diagnostics(entry.log, entry.state === "failed");
        if (clippyAdvisory) {
          entry.advisories = { clippy: await clippyWarnings(entry.log) };
        }
      } finally { processing(); }
      save(resultPath, result);
      if (request.stopProtocol === stopProtocol) control.check();
      if (entry.state === "failed") break;
    }
    let status, sourceRefusal;
    try { status = captureCommitInputStatus(request.root, childEnv); }
    catch (error) {
      sourceRefusal = error.refusal ?? { code: "input_unavailable", message: error.message.slice(0, 4096) };
    }
    result.sourceIdAfter = sourceRefusal ? null : status.sourceId;
    const comparisonAfter = compareSourceIds(result.sourceIdBefore, result.sourceIdAfter);
    if (request.input === "commit") {
      result.input.after = sourceRefusal ? { clean: false, refusal: sourceRefusal }
        : { commit: status.sourceId.commit, tree: status.sourceId.tree,
          clean: commitInputStatusClean(status), paths: status.entries };
      result.input.outcome = comparisonAfter === "matched" ? "clean"
        : comparisonAfter === "mismatch" ? "input_changed" : "input_unverified";
    }
    if (comparisonAfter !== "matched") {
      throw because(comparisonAfter === "unknown" ? "input-unverified" : "input-changed",
        new Error(sourceRefusal ? `source_id unavailable after execution: ${sourceRefusal.message}`
          : comparisonAfter === "unknown" ? "source_id formats are incomparable after execution; stage outcomes are retained"
          : "source_id changed during execution; stage results do not validate the current source\n"
            + sourceIdDifference(result.sourceIdBefore, result.sourceIdAfter)));
    }
    result.state = result.stages.every((stage) => stage.state === "passed") ? "passed" : "failed";
    result.exitCode = result.stages.find((stage) => stage.state === "failed")?.code || (result.state === "passed" ? 0 : 1);
    if (result.input?.kind === "commit") {
      result.input.eligible = commitInputEligible(result);
      if (!result.input.eligible && result.state === "passed") {
        result.state = "failed";
        result.exitCode = 1;
        result.reason = result.sourceIdAfter ? "input-changed" : "input-unverified";
      }
    }
  } catch (error) {
    result.state = "failed"; result.exitCode = 1; result.error = boundedRunError(error.message, runDir);
    result.reason = error.reason ?? "launcher-error";
    if (error.artifactLimit) unavailableResultInput(result, error);
    if (result.input?.kind === "commit") result.input.eligible = false;
    if (error.reason === "stopped") Object.assign(result, { interrupted: true, stop: error.stop });
    for (const stage of result.stages) if (stage.state === "running") { stage.state = "failed"; stage.error = result.error; }
  }
  // The live result now holds provisional terminal fields. Through the waits
  // before the terminal save, the stop lock and the last stop check, only the
  // saved running record's heartbeat moves; the terminal save stops it.
  clearInterval(heartbeat);
  const savedHeartbeat = startSavedHeartbeat(resultPath, result.heartbeat?.everyMs);
  // The same lock orders stop acceptance against this final terminal save.
  // No process is launched or waited on while the lock is held.
  const commit = async () => {
    const windowsJob = request?.stopProtocol === stopProtocol;
    if (control && (!cleanupUnconfirmed || windowsJob)) {
      try { await control.settle(); }
      catch (error) {
        if (!cleanupUnconfirmed) {
          Object.assign(result, { state: "failed", exitCode: 1, reason: error.reason ?? "launcher-error",
            error: boundedRunError(error.message, runDir) });
        }
        if (error.reason === "stopped") Object.assign(result, { reason: "stopped", interrupted: true, stop: error.stop });
      }
    }
    if (windowsJob && result.reason === "stopped") {
      // Earlier commands already settled. Their receipts say nothing about
      // the command that was active when the stop was accepted.
      const current = windowsStopCommand?.entry.cleanup;
      const confirmed = !windowsStopCommand || current?.confirmed === true;
      result.runCleanup = {
        scope: "windows-jobs",
        confirmed,
        activeProcesses: windowsStopCommand ? current?.activeProcesses ?? null : 0,
        ...(windowsStopCommand && { command: { kind: windowsStopCommand.kind, name: windowsStopCommand.entry.name } }),
        disposition: confirmed ? "none" : "retain-evidence-and-contact-run-owner",
      };
    } else if (cleanupUnconfirmed) {
      Object.assign(result, { state: "failed", exitCode: 1, reason: "process-cleanup-unconfirmed" });
      delete result.interrupted;
      delete result.stop;
    }
    clearInterval(savedHeartbeat);
    result.ended = new Date().toISOString();
    if (result.input?.kind === "commit" && (result.state !== "passed" || result.input.outcome !== "clean")) result.input.eligible = false;
    try { encodeRunRecord(result, "results.json"); }
    catch (error) {
      if (!error.artifactLimit) throw error;
      unavailableResultInput(result, error);
    }
    save(resultPath, result);
    await writeRunTimings(runDir, result);
    rmSync(join(runDir, ".exe-digest-cache.tsv"), { force: true });
  };
  try {
    if (control) {
      try {
        await withStopLock(runDir, commit, {
          ...(stopLockAcquireMs !== undefined ? { acquireWindowMs: stopLockAcquireMs } : {}),
          onReleaseError: (error) => {
          result.stopLockWarning = `stop lock removal failed: ${error.code ?? "unknown"}`;
          try { save(resultPath, result); } catch { /* terminal result was already saved */ }
        } });
      } catch (error) {
        if (!error.stopLockTimeout) throw error;
        // A dead CLI may have left the lock. No process is running here; do
        // not lose terminal delivery or guess that it is safe to remove it.
        // commit inspects the retained intent again immediately before saving.
        result.stopLockWarning = "stop lock timed out; terminal save used the latest retained intent";
        await commit();
      }
    } else await commit();
  }
  finally { clearInterval(savedHeartbeat); control?.close(); }
  return result;
}

// A terminal result, as every reader of results.json tells it, TermAl's
// included: never replaced.
const isTerminal = (result) => ["passed", "failed"].includes(result.state) && Boolean(result.ended)
  && Number.isInteger(result.exitCode);

// How a reader tells a run's state from results.json alone. The pid is never
// consulted: after a kill it may already belong to an unrelated process.
export function runLiveness(result, now = Date.now()) {
  if (isTerminal(result)) return result.state;
  const at = Date.parse(result.heartbeat?.at ?? "");
  const everyMs = result.heartbeat?.everyMs;
  if (!Number.isFinite(at) || !Number.isInteger(everyMs) || everyMs <= 0) return "unknown";
  return now - at > heartbeatStaleAfterMs(everyMs) ? "interrupted" : "running";
}

const completionReasons = new Set(["own-run-registration-unconfirmed", "test-run-wait-refused", "test-run-wait-unconfirmed", "request-selection-unconfirmed", "request-selection-changed", "input-not-clean", "input-unverified", "input-capture-failed", "request-publication-failed", "input-changed", "preflight-failed",
  "spawn-failed", "stage-failed", "launcher-error", "stopped", "helper-start-failed", "process-cleanup-unconfirmed",
  "stop-request-invalid", "stop-request-unreadable"]);
const stageHasFailures = (entry) => entry.tests?.failures > 0 || entry.tests?.failed > 0;
function stageState(entry) {
  if (entry.signal) return "interrupted";
  if (entry.outcome === "unknown") return "unknown";
  if (entry.state === "skipped") return "unrun";
  if (entry.state === "passed") {
    if (entry.error || stageHasFailures(entry)) return "failed";
    if (!Number.isSafeInteger(entry.code)) return "unknown";
    return entry.code === 0 ? "passed" : "failed";
  }
  return ["failed", "running", "unrun"].includes(entry.state) ? entry.state : "unknown";
}
function stateCounts(entries, state) {
  const counts = { total: entries.length, passed: 0, failed: 0, interrupted: 0, running: 0, unrun: 0, unknown: 0 };
  for (const entry of entries) counts[state(entry)] += 1;
  return counts;
}
function completionInput(request, result, stoppedWindowsJob) {
  const values = [request.sourceId, result.sourceIdBefore, result.sourceIdAfter];
  const comparisons = values.map((value) => compareSourceIds(request.sourceId, value));
  const mismatch = comparisons.includes("mismatch");
  // An accepted Windows stop can replace input-changed as the terminal reason
  // before the worker has captured its final source sample.
  const comparison = result.reason === "input-changed" || (stoppedWindowsJob && mismatch) ? "mismatch"
    : comparisons.includes("unknown") ? "unknown"
      : mismatch ? "mismatch" : "matched";
  return { comparison };
}

// Read metadata only. Logs and saved diagnostic/error prose never enter this
// projection. A launch snapshot can be supplied by the executing process.
export function completionMetadata(request, result, now = Date.now()) {
  const entries = (value) => Array.isArray(value)
    ? value.map((entry) => entry !== null && typeof entry === "object" && !Array.isArray(entry) ? entry : {}) : [];
  const stages = entries(result.stages);
  const preflight = entries(result.preflight);
  const stoppedWindowsJob = result.reason === "stopped" && result.interrupted === true
    && (result.stop?.protocol === stopProtocol || request.stopProtocol === stopProtocol);
  const input = completionInput(request, result, stoppedWindowsJob);
  const liveness = runLiveness(result, now);
  const inferredInterruption = liveness === "interrupted" && !isTerminal(result) && result.interrupted !== true;
  const interrupted = result.interrupted === true || stages.some((entry) => Boolean(entry.signal)) || liveness === "interrupted";
  const contradictory = result.exitCode !== 0 || Boolean(result.error) || stages.length === 0
    || stages.some((entry) => entry.state !== "passed" || entry.code !== 0 || entry.error || entry.signal || entry.outcome
      || stageHasFailures(entry))
    || preflight.some((entry) => entry.code !== 0 || entry.error || entry.signal);
  const verdict = interrupted ? "INTERRUPTED" : liveness === "passed"
    ? input.comparison === "mismatch" || contradictory ? "FAIL" : input.comparison === "matched" ? "PASS" : "UNKNOWN"
    : { failed: "FAIL", running: "RUNNING", unknown: "UNKNOWN" }[liveness] ?? "UNKNOWN";
  const terminal = isTerminal(result);
  const start = Date.parse(request.started ?? result.started);
  const end = Date.parse(result.ended);
  const elapsed = !result.interrupted && terminal && Number.isFinite(start) && Number.isFinite(end) && end >= start
    ? { ms: end - start, basis: "launch-to-terminal" }
    : { ms: "unknown", basis: result.interrupted ? "recovery-end" : "unavailable" };
  const failed = stages.find((entry) => stageState(entry) === "failed" || entry.signal);
  const interruptedStage = inferredInterruption ? stages.find((entry) => entry.state === "running") : failed;
  const stage = typeof failed?.name === "string" && recordToken.test(failed.name) ? failed.name : null;
  const recoveredStage = typeof result.recovered?.stage === "string" && recordToken.test(result.recovered.stage)
    ? result.recovered.stage : typeof interruptedStage?.name === "string" && recordToken.test(interruptedStage.name)
      ? interruptedStage.name : stage;
  const exit = Number.isInteger(result.exitCode) ? result.exitCode : null;
  const inputUnverified = verdict === "UNKNOWN" && terminal && liveness === "passed" && input.comparison === "unknown";
  const reason = stoppedWindowsJob ? "stopped" : input.comparison === "mismatch" ? "input-changed"
    : inputUnverified ? "input-unverified"
      : result.reason === "stopped" ? "stopped" : inferredInterruption ? "heartbeat-stale" : interrupted ? "interrupted" : completionReasons.has(result.reason) ? result.reason
      : verdict === "PASS" ? "completed" : !terminal ? "no-terminal-result" : failed ? "stage-failed" : "launcher-error";
  const blocker = interrupted ? { reason: "interrupted", stage: recoveredStage }
    : inputUnverified ? { reason: "no-terminal-result", basis: "input-unverified" }
      : !terminal ? { reason: "no-terminal-result" }
      : failed ? { reason: "stage-failed", stage, exit: Number.isInteger(failed.code) ? failed.code : null }
        : { reason: "runner-failed", exit,
          ...(liveness === "passed" ? { basis: input.comparison === "mismatch" ? reason : "contradictory-result" } : {}) };
  return { verdict, terminal, exit, reason, input, elapsed, blocker,
    stages: stateCounts(stages, stageState),
    stageDetails: stages.map((entry) => {
      const name = typeof entry.name === "string" && recordToken.test(entry.name) ? entry.name : null;
      return { name, state: name === null ? "unknown" : stageState(entry),
        exit: name !== null && Number.isSafeInteger(entry.code) ? entry.code : "unknown" };
    }),
    preflight: stateCounts(preflight, (entry) => entry.signal ? "interrupted"
      : entry.outcome === "unknown" || !Number.isInteger(entry.code) ? "unknown" : entry.code === 0 && !entry.error ? "passed" : "failed") };
}

function renderCompletion(runDir, request, result, now) {
  const metadata = completionMetadata(request, result, now);
  // These two lines are a live TermAl reader contract, not stylistic choices.
  const lines = [`${metadata.verdict} ${basename(runDir)} exit=${metadata.terminal ? metadata.exit : "unknown"}`,
    `results: ${join(runDir, "results.json")}`,
    // The supported focused/full modes have 1/12 stages, within the host's
    // bounded completion window. Preserve every stage for larger saved runs.
    ...metadata.stageDetails.map((stage) => `${stage.name ?? "unknown-stage"}: ${stage.state} exit=${stage.exit} log=${
      stage.name === null ? "unknown" : join(runDir, `${stage.name}.log`)}`),
    `reason: ${metadata.reason}`,
    ...["stages", "preflight"].map((kind) => `${kind}: ${Object.entries(metadata[kind]).map(([name, count]) => `${name}=${count}`).join(" ")}`),
    `elapsed: ms=${metadata.elapsed.ms} basis=${metadata.elapsed.basis}`,
    `input: ${metadata.input.comparison}; source_id; boundary comparison only, not host check credit`];
  const registration = registrationLine(result.registration ?? request.registration, result.hostWait);
  if (registration) lines.push(registration);
  const hostWait = ownRunWaitLine(result.hostWait);
  if (hostWait) lines.push(hostWait);
  const parallelismLine = formatWindowsParallelismLine(result.windowsParallelism);
  if (parallelismLine) lines.push(parallelismLine);
  const peakCommitLine = formatPeakCommitLine(result.peakCommit);
  if (peakCommitLine) lines.push(peakCommitLine);
  if (request.input === "commit") {
    const input = result.input;
    const objectId = (value) => typeof value === "string" && /^(?:[a-f0-9]{40}|[a-f0-9]{64})$/u.test(value) ? value : "unknown";
    const outcome = ["clean", "input_changed", "input_unverified"].includes(input?.outcome) ? input.outcome
      : input?.cleanBefore === false ? "refused-not-clean" : "unknown";
    lines.push(`committed-input: commit=${quote(objectId(input?.commit))} tree=${quote(objectId(input?.tree))} outcome=${quote(outcome)} eligible=${input?.eligible === true}`);
  }
  if (["stage", "startup", "between-stages", "finishing"].includes(result.recovered?.phase)) {
    const stage = typeof result.recovered.stage === "string" && recordToken.test(result.recovered.stage)
      ? result.recovered.stage : null;
    lines.push(`recovery: phase=${result.recovered.phase} stage=${quote(stage)}`);
  }
  if (result.reason === "stopped" && result.stop) {
    lines.push(`stop: actor=${quote(result.stop.actor)} reason=${quote(result.stop.reason)} requestedAt=${quote(result.stop.requestedAt)}`);
  }
  if (result.reason === "stopped"
    && (result.stop?.protocol === stopProtocol || request.stopProtocol === stopProtocol)) {
    const { confirmed, activeProcesses, command } = result.runCleanup ?? {};
    const status = confirmed === true && activeProcesses === 0 ? "confirmed" : "unconfirmed";
    const active = Number.isInteger(activeProcesses) && activeProcesses >= 0 && activeProcesses < 0xffffffff
      ? activeProcesses : "unknown";
    const name = typeof command?.name === "string" ? command.name : "";
    const validCommand = command?.kind === "stage" ? recordToken.test(name)
      : command?.kind === "preflight" && (recordToken.test(name) || binaryEnvName.test(name));
    if (validCommand) {
      lines.push(`${command.kind} cleanup: ${command.name} status=${status} activeProcesses=${active}`);
    }
    const disposition = status === "confirmed" ? "none" : "retain-evidence-and-contact-run-owner";
    lines.push(`run cleanup: status=${status} scope=windows-jobs activeProcesses=${active} disposition=${disposition}`);
  }
  if (request.item !== undefined) lines.push(`ITEM ${quote(request.item)}`);
  else lines.push("item: undeclared");
  if (request.nextTransition !== undefined) {
    lines.push(`NEXT OWNER ${quote(request.nextTransition.owner)}`, `NEXT ACTION ${quote(request.nextTransition.action)}`);
    if (metadata.verdict !== "PASS") lines.push(`BLOCKER ${quote(metadata.blocker)}`);
  }
  // Fixed coverage metadata, never arbitrary text copied from results.json.
  lines.push(...sourceIdLimitations());
  return `${lines.join("\n")}\n`;
}

export async function summarize(runDir, { now = Date.now(), request, result } = {}) {
  if (!request) {
    try { request = completionRequest(runDir); }
    catch { request = {}; }
  }
  result ??= readResults(runDir);
  return renderCompletion(runDir, request, result, now);
}

// Explicit, bounded failure investigation. This is never called by a default
// summary, notification, completion or recovery.
export async function inspectFailure(runDir, selector, maxChars = diagnosticLimit) {
  if (!Number.isInteger(maxChars) || maxChars < 1 || maxChars > inspectionLimit) {
    throw usageFailure("--max-chars requires an integer from 1 to 6000");
  }
  const result = readResults(runDir);
  const preflight = typeof selector === "string" && selector.startsWith("preflight:");
  const name = preflight ? selector.slice("preflight:".length) : selector;
  const entry = (preflight ? result.preflight : result.stages)?.find((candidate) => candidate.name === name);
  if (!entry) throw usageFailure("inspection selector is unavailable");
  const failed = preflight ? entry.code !== 0 || Boolean(entry.error) || Boolean(entry.signal)
    : entry.state === "failed" || stageState(entry) === "failed" || Boolean(entry.signal);
  if (!failed) throw usageFailure("inspection requires a failed stage or preflight probe");
  const lines = [`inspection: ${quote(selector)} max-chars=${maxChars}`, `results: ${join(runDir, "results.json")}`];
  // Only this opt-in path reads the selected saved diagnostic prose. Full logs
  // remain available at their locator, without executing or changing a run.
  if (typeof entry.log === "string") lines.push(`log: ${quote(entry.log)}`);
  const text = [entry.error, entry.reported, entry.diagnostics?.text].filter((value) => typeof value === "string" && value).join("\n");
  lines.push(text ? text.slice(0, maxChars) : "inspection: no-saved-excerpt");
  if (text.length > maxChars || entry.diagnostics?.truncated) lines.push("inspection: truncated; full log at locator");
  return `${lines.join("\n")}\n`;
}

// The executor a run published: its process id, its host and, from the
// executor itself, its creation time. A run from before executors were
// recorded names the id alone, with no host. Anything else cannot be
// identified.
function recordedExecutor(result) {
  const { executor } = result;
  if (executor !== undefined) {
    if (executor === null || typeof executor !== "object" || !Number.isSafeInteger(executor.pid) || executor.pid <= 0
      || !(executor.created === null || wellFormedCreated(executor.created))
      || !wellFormedHost(executor.host)) {
      return { unidentifiable: true };
    }
    return { pid: executor.pid, created: executor.created, host: executor.host };
  }
  if (result.pid === undefined) return null;
  return Number.isSafeInteger(result.pid) && result.pid > 0 ? { pid: result.pid, created: null } : { unidentifiable: true };
}

const refused = (reason, message) => Object.assign(new Error(message), { refused: true, refusalReason: reason });

// Settles a run whose executor has ended without saving a result, once, on
// request. It writes the result TermAl's launcher and reader already agree on
// for an interrupted run: failed, `interrupted: true`, an error beginning
// "interrupted:", and the stage that was running failed with an unknown
// outcome. It asks the system whether the recorded executor still exists and
// never kills, reruns or notifies. A terminal run is left as it is; a run
// whose executor may be alive, cannot be identified or never published itself
// is refused without changing a file. `recovery.lock` serialises recoveries
// and is released after every attempt; one a killed recovery left makes the
// next refuse and name it.
export async function recoverRun(runDir, {
  identify = processIdentity, now = () => new Date(), write = save, host = processHost(),
} = {}) {
  const path = join(runDir, "results.json");
  const read = () => {
    let current;
    try { current = readResults(runDir); }
    catch { throw refused("results-unreadable", "results.json cannot be read as JSON"); }
    if (!current || typeof current !== "object" || current.runId !== basename(runDir) || !Array.isArray(current.stages)) {
      throw refused("results-mismatch", `results.json does not describe run ${basename(runDir)}`);
    }
    return current;
  };
  const seen = read();
  if (isTerminal(seen)) return { settled: false, result: seen };
  const executor = recordedExecutor(seen);
  if (executor === null) throw refused("executor-unpublished", "the run has not published its executor; it may still be starting");
  if (executor.unidentifiable) throw refused("executor-unidentifiable", "the run's record of its executor is malformed, so it cannot be identified");
  // Its id is asked of this system only where the executor ran on it.
  if (executor.host && !sameHost(executor.host, host)) {
    throw refused("executor-elsewhere", `executor ${executor.pid} ran as ${describeHost(executor.host)}, not ${describeHost(host)}, so its id cannot be asked here`);
  }
  if (executor.created !== null && executor.created.split(":", 1)[0] !== createdFamilies[host.platform]) {
    throw refused("executor-elsewhere", `executor ${executor.pid}'s creation time is not one ${host.platform} gives, so it ran elsewhere`);
  }
  const found = identify(executor.pid);
  if (found.state === "unknown") throw refused("executor-unknown", `cannot tell whether executor ${executor.pid} is alive: ${found.why}`);
  if (found.state === "alive") {
    if (executor.created === null) {
      throw refused("executor-unidentifiable", `a process with executor id ${executor.pid} exists, and the run recorded no creation time to tell it from a later one`);
    }
    if (sameCreation(executor.created, found)) throw refused("executor-alive", `executor ${executor.pid} is alive; a stale heartbeat does not end a run`);
    if (!wellFormedCreated(found.created) || found.created.split(":", 1)[0] !== executor.created.split(":", 1)[0]) {
      throw refused("executor-unidentifiable", `executor ${executor.pid}'s creation time cannot be compared with the recorded one`);
    }
  } else if (found.state !== "gone") {
    throw refused("executor-unknown", `cannot tell whether executor ${executor.pid} is alive: unreadable answer`);
  }
  const lock = join(runDir, "recovery.lock");
  let locked = false;
  try { namedIfSlow("recovery lock", () => closeSync(openSync(lock, "wx", 0o600))); locked = true; }
  catch (error) { if (error.code !== "EEXIST") throw error; }
  try {
    // Gone is final: a dead executor writes nothing more. Read again under
    // the lock, since the executor may have saved a terminal result before
    // it ended, or an earlier recovery may have settled the run.
    const result = read();
    if (isTerminal(result)) return { settled: false, result };
    if (!locked) throw refused("recovery-lock-held", `another recovery of this run is in progress, or one was killed before releasing ${lock}`);
    const { stages } = result;
    const running = stages.find((stage) => stage.state === "running");
    const finished = stages.filter((stage) => stage.state !== "unrun" && stage.state !== "running");
    const phase = running ? "stage" : finished.length === 0 ? "startup"
      : stages.some((stage) => stage.state === "unrun") && !finished.some((stage) => stage.state === "failed")
        ? "between-stages" : "finishing";
    const at = now().toISOString();
    const why = found.state === "gone" ? "no process has its id" : "its id now names a later process";
    const interruption = `executor ${executor.pid} ended without saving a terminal result (${why})`;
    if (running) {
      Object.assign(running, { state: "failed", outcome: "unknown",
        error: `interrupted: ${interruption}; this stage's outcome is unknown` });
    }
    Object.assign(result, {
      state: "failed",
      exitCode: 1,
      interrupted: true,
      error: `interrupted: ${interruption}; no stage was rerun`,
      ended: at,
      recovered: { at, phase, stage: running?.name ?? (phase === "between-stages" ? finished.at(-1).name : null),
        executor, found: why, lastHeartbeat: result.heartbeat?.at ?? null },
    });
    write(path, result);
    return { settled: true, result };
  } finally {
    if (locked) namedIfSlow("recovery lock release", () => rmSync(lock, { force: true }));
  }
}

export { formatWindowsSupervisorInspection };

export function directChildrenOfPid(parentPid, {
  platform = process.platform, probes = systemProbes, env = process.env,
  root = repository, cacheKey = identityScratchKey,
} = {}) {
  const readOnlyProbes = typeof probes?.readOnlyPowerShell === "function"
    ? { ...probes, powershell: probes.readOnlyPowerShell }
    : probes;
  return queryDirectChildrenOfPid(parentPid, {
    platform, probes: readOnlyProbes, wmiFileTime, warnWhileBlocking, env, root, cacheKey,
  });
}

// One-shot, strictly read-only inspection for an interrupted detached Windows
// FULL with a missing cleanup receipt. Never mutates run files, never creates
// PowerShell scratch directories, never takes recovery locks, never kills
// processes, and never grants gate credit.
export async function inspectWindowsSupervisor(runDir, {
  host = processHost(),
  probes = systemProbes,
  env = process.env,
  root = repository,
  readJson: readJsonFile = readJson,
  identify,
  listDirectChildren,
  now = Date.now(),
} = {}) {
  const readOnlyProbes = typeof probes?.readOnlyPowerShell === "function"
    ? { ...probes, powershell: probes.readOnlyPowerShell }
    : probes;
  const identifyExecutor = identify ?? ((pid) => processIdentity(pid, { platform: host.platform, probes: readOnlyProbes, env, root }));
  const listChildren = listDirectChildren ?? ((pid) => directChildrenOfPid(pid, { platform: host.platform, probes: readOnlyProbes, env, root }));
  return inspectWindowsSupervisorRun(runDir, {
    readJson: readJsonFile,
    recordedExecutor,
    completionMetadata,
    host,
    sameHost,
    wellFormedHost,
    wellFormedCreated,
    sameCreation,
    identify: identifyExecutor,
    listDirectChildren: listChildren,
    stopProtocol,
    now,
  });
}

export async function notifyRun(runDir, env = process.env, send = runCommand, launchRequest) {
  const targetFile = join(runDir, "notification.target.json");
  const messageFile = join(runDir, "notification.message.txt");
  let request = launchRequest;
  if (!request && (!exists(targetFile) || !exists(messageFile))) request = completionRequest(runDir);
  // New runs pin the route before execution; old frozen bodies keep their
  // original request route and key. Only new targets pin a second recipient.
  if (!exists(targetFile)) {
    // Pin a legacy run's single recipient before its first retry. Never add
    // a next-owner send to a historical body. Concurrent retries read the
    // same published winner rather than use a local, possibly different intent.
    const { runId, root, owner, notifyTo } = request;
    publish(targetFile, `${JSON.stringify({ runId, root, owner, notifyTo })}\n`);
  }
  const target = readJson(targetFile);
  const result = readJson(join(runDir, "results.json"));
  if (!["passed", "failed"].includes(result.state) || !result.ended) throw usageFailure("cannot notify before terminal results are saved");
  const cli = validateNotification(target, env);
  if (!exists(messageFile)) {
    publish(messageFile, await summarize(runDir, { request, result }));
  }
  const recipients = [{ to: target.notifyTo, key: `engram-tests:${target.runId}` }];
  if (target.nextOwner && target.nextOwner !== target.notifyTo && target.nextOwner !== target.owner) {
    recipients.push({ to: target.nextOwner, key: `engram-tests:${target.runId}:next-owner` });
  }
  const deliveries = [];
  for (const { to, key } of recipients) {
    const args = ["mailbox", "send", "--to", to, "--message-file", messageFile,
      "--idempotency-key", key, "--json"];
    const log = join(runDir, `notification-${randomUUID()}.log`);
    let outcome;
    // The mailbox CLI can be slow on a busy host; a send still running after
    // ten seconds is named once, and the warning never changes its outcome.
    try { outcome = await asOneOperation("completion notification", () => send(cli, args, { cwd: target.root, env, log })); }
    catch (error) { outcome = { code: null, error: error.message }; }
    deliveries.push({ ...outcome, log, attempted: new Date().toISOString(), to, key });
  }
  const { to: _to, key: _key, ...primary } = deliveries[0];
  const ok = deliveries.every(({ code, error }) => code === 0 && !error);
  const receipt = { ...primary, ok, ...(deliveries.length > 1 ? { deliveries } : {}) };
  save(join(runDir, "notification.json"), receipt);
  if (!ok) throw Object.assign(usageFailure("notification failed; tests were NOT rerun"),
    { runDir, retry: "notify" });
  return receipt;
}

function startupReceipt(runDir, pid, completion) {
  const request = readJson(join(runDir, "request.json"));
  const result = readJson(join(runDir, "results.json"));
  const registration = registrationLine(result.registration ?? request.registration, result.hostWait);
  const hostWait = ownRunWaitLine(result.hostWait);
  return `STARTED ${runDir}\npid=${pid} completion=${completion}\nmanifest=${join(runDir, "input.json")}\nbasis=source_id\n`
    + (registration ? `${registration}\n` : "") + (hostWait ? `${hostWait}\n` : "");
}

async function finish(runDir, { foregroundReceipt = false, workerHandshake = false } = {}) {
  // Whether to notify is read before any stage runs: a stage can rewrite or
  // break request.json. A request that cannot be read fails the run anyway.
  let request;
  try { request = completionRequest(runDir); } catch { request = {}; }
  const result = await executeRun(runDir, process.env, async () => {
    if (foregroundReceipt) process.stdout.write(startupReceipt(runDir, process.pid, "host-process-wait"));
    if (workerHandshake && process.send) {
      await new Promise((done, reject) => process.send({ ready: true }, (error) => error ? reject(error) : done()));
      process.disconnect();
    }
  });
  process.exitCode = result.exitCode;
  try {
    process.stdout.write(await summarize(runDir, { request, result }));
    if (request.notifyTo) {
      try { await notifyRun(runDir, process.env, runCommand, request); }
      catch { process.stderr.write(`notification failed; tests were NOT rerun\nresults: ${join(runDir, "results.json")}\nretry: notify ${quote(runDir)}\n`); process.exitCode ||= 1; }
    }
  } finally {
    // The record describes validation only, and ends this process's stdout
    // whatever happened after the stages.
    process.stdout.write(machineRecord(result.plan ?? {}, result));
  }
}

export async function startDetached(runDir, env = process.env, write = (text) => process.stdout.write(text)) {
  const request = readJson(join(runDir, "request.json"));
  if (request.detached !== true) throw new Error("detached launch requires a run created with detached: true");
  if (request.notifyTo) validateNotification(request, env);
  // No inherited terminal handles: process lifetime is independent of the turn.
  const fd = namedIfSlow("worker log creation", () => openSync(join(runDir, "launcher.log"), "wx", 0o600));
  // From the spawn to the worker's readiness message: a cold start past ten
  // seconds is named. Settled once the worker is ready or has failed.
  const starting = warnWhileRunning("worker startup");
  try {
    const child = spawn(process.execPath, [script, "_run", runDir],
      { detached: true, windowsHide: true, stdio: ["ignore", fd, fd, "ipc"], env });
    // The completion handle also lets fixtures await child exit before cleanup.
    const completion = new Promise((done) => {
      let error;
      child.once("error", (value) => { error = value.message; });
      child.once("close", (code, signal) => done({ code, signal, error }));
    });
    // One startup handshake, not test polling. Early admission/read errors are
    // returned to the caller before it is told to yield; EEXIST preserves owner.
    await new Promise((done, reject) => {
      child.once("error", reject);
      const failed = (code) => reject(new Error(`worker startup failed (${code}); see ${join(runDir, "launcher.log")}`));
      // Wait for channel closure, not just process exit: a readiness message
      // can still be pending when the process has already ended.
      child.once("close", failed);
      child.once("message", (message) => {
        if (message.ready !== true) { reject(new Error("invalid worker startup response")); return; }
        child.removeListener("close", failed);
        done();
      });
    });
    starting();
    child.unref();
    write(startupReceipt(runDir, child.pid, request.notifyTo ? `mailbox:${request.notifyTo}` : "host-test-run-wait")
      + "End your turn; do not poll. Missing terminal results mean running/interrupted, not PASS; "
      + `\`node scripts/test-launcher.mjs summary "${runDir}"\` tells which from the heartbeat.\n`);
    return { child, completion };
  } catch (error) {
    starting();
    // A worker can finish an already-recorded input refusal before it sends
    // readiness. Preserve that fixed reason instead of calling it a crash.
    let reason = "worker-startup-failed";
    try {
      const result = readJson(join(runDir, "results.json"));
      if (request.input === "commit" && isTerminal(result) && result.reason === "input-not-clean"
          && result.input?.kind === "commit" && result.input.cleanBefore === false) reason = "input-not-clean";
      if (isTerminal(result) && ["request-selection-unconfirmed", "request-selection-changed"].includes(result.reason)) reason = result.reason;
      if (isTerminal(result) && ["own-run-registration-unconfirmed", "test-run-wait-refused", "test-run-wait-unconfirmed"].includes(result.reason)) reason = result.reason;
    } catch { /* unreadable startup artifacts retain the startup diagnosis */ }
    throw Object.assign(error, { runDir, safeCompletionText: reason,
      launcherLog: join(runDir, "launcher.log") });
  } finally { closeSync(fd); }
}

// An error escaping a worker must not replace the admitted owner's artifacts.
// Keep its stack and cause in a separate exclusive file, never in completion.
function workerFailure(runDir, error) {
  const failure = Object.assign(new Error("worker failure", { cause: error }), {
    runDir, safeCompletionText: ["execution-lock-held", "execution-admission-failed"].includes(error?.reason)
      ? error.reason : "worker-runtime-failed",
  });
  try {
    const workerLog = join(runDir, `worker-error-${randomUUID()}.log`);
    const text = `${inspect({ stack: error?.stack ?? String(error), cause: error?.cause },
      { customInspect: false, depth: 8 })}\n`;
    namedIfSlow("run diagnostic write", () => writeFileSync(workerLog, text, { flag: "wx", mode: 0o600 }));
    failure.workerDiagnosticLog = workerLog;
  } catch {
    // Missing paths, disk space or permissions cannot mask the worker failure.
    failure.workerDiagnosticMissing = true;
  }
  return failure;
}

async function main(args) {
  const mode = args.shift();
  if (mode === "stop") {
    const runId = args.shift();
    let actor, reason;
    while (args.length) {
      const flag = args.shift(), value = args.shift();
      if (flag === "--actor" && actor === undefined) actor = value;
      else if (flag === "--reason" && reason === undefined) reason = value;
      else throw usageFailure("stop requires RUN_ID --reason TEXT --actor TEXT, each once");
    }
    const stopped = await requestStop(runId, { root: repository, actor, reason });
    process.stdout.write(stopped.terminal ? `Already terminal; nothing stopped. ${runId}\n`
      : `Stop requested; cleanup and terminal notification are pending. ${runId}\nrequest: ${join(stopped.runDir, "stop.request.json")}\n${stopped.warning ? `warning: ${stopped.warning}\n` : ""}`);
    return;
  }
  if (["summary", "timings", "inspect-supervisor", "notify", "recover", "_run"].includes(mode)) {
    if (mode === "summary" && args.length > 1) {
      const runDir = resolve(args.shift());
      let selector, maxChars = diagnosticLimit;
      const seen = new Set();
      while (args.length) {
        const flag = args.shift();
        if (seen.has(flag)) throw usageFailure("duplicate inspection option");
        seen.add(flag);
        if (flag === "--stage") selector = args.shift();
        else if (flag === "--max-chars") maxChars = Number(args.shift());
        else throw usageFailure("invalid inspection option");
      }
      if (!selector) throw usageFailure("explicit inspection requires --stage NAME");
      process.stdout.write(await inspectFailure(runDir, selector, maxChars)); return;
    }
    if (args.length !== 1) throw usageFailure(`${mode} requires one run directory`);
    const runDir = resolve(args[0]);
    if (mode === "summary") { process.stdout.write(await summarize(runDir)); return; }
    if (mode === "timings") { process.stdout.write(await formatRunTimings(runDir)); return; }
    if (mode === "inspect-supervisor") {
      process.stdout.write(formatWindowsSupervisorInspection(await inspectWindowsSupervisor(runDir)));
      return;
    }
    if (mode === "recover") {
      // Only the summary follows: a recovered run is not a run to record again.
      let settled;
      try { ({ settled } = await recoverRun(runDir)); }
      catch (error) {
        if (!error.refused) throw error;
        process.stderr.write(`REFUSED recover; ${error.refusalReason}; nothing changed\nresults: ${join(runDir, "results.json")}\n`);
        if (error.refusalReason === "recovery-lock-held") process.stderr.write(`lock: ${join(runDir, "recovery.lock")}\n`);
        process.exitCode = 1;
        return;
      }
      process.stdout.write(await summarize(runDir));
      process.stdout.write(`${settled ? "Settled as interrupted" : "Already terminal"}; tests not rerun.\n`);
      return;
    }
    if (mode === "notify") {
      try { await notifyRun(runDir); }
      catch (error) { throw Object.assign(error, { runDir, retry: "notify" }); }
      console.log(`Notification sent; tests not rerun. ${runDir}`); return;
    }
    try { await finish(runDir, { workerHandshake: true }); }
    catch (error) { throw workerFailure(runDir, error); }
    return;
  }
  if (!["full", "focused"].includes(mode)) throw usageFailure("usage: test-launcher.mjs full|focused [--input commit] [--request-message-id MESSAGE_ID] [--notify SESSION] [--detach] [--item TEXT] [--next-owner SESSION --next-action TEXT] [--require-binary-env NAME] [-- COMMAND ARGS...] | summary RUN_DIR [--stage NAME --max-chars N] | inspect-supervisor RUN_DIR | notify|recover RUN_DIR | stop RUN_ID --reason TEXT --actor TEXT");
  let notifyTo, detach = false, item, nextOwner, nextAction, input, requestMessageId;
  const metadataFlags = new Set();
  const requiredBinaryEnv = [];
  while (args.length && args[0] !== "--") {
    const flag = args.shift();
    if (flag === "--detach") detach = true;
    else if (flag === "--input" && input === undefined && args[0] === "commit") input = args.shift();
    else if (flag === "--request-message-id" && requestMessageId === undefined) {
      requestMessageId = args.shift();
      if (requestMessageId === undefined) throw usageFailure("--request-message-id requires a value");
      try { validateRequestMessageSelection({ requestMessageId }); }
      catch (error) { throw usageFailure(error.message); }
    }
    else if (["--item", "--next-owner", "--next-action"].includes(flag)) {
      if (metadataFlags.has(flag)) throw usageFailure(`${flag} may be supplied only once`);
      metadataFlags.add(flag);
      const value = args.shift();
      if (value?.startsWith("--")) throw usageFailure(`${flag} requires a value, not a flag`);
      if (flag === "--item") item = value;
      else if (flag === "--next-owner") nextOwner = value;
      else nextAction = value;
      launchText(value, flag, flag === "--next-action" ? 2000 : 256, flag === "--next-owner");
    }
    else if (flag === "--notify") {
      if (notifyTo !== undefined) throw usageFailure("--notify may be supplied only once");
      if (!args[0]?.trim() || args[0].trim().startsWith("-")) throw usageFailure("--notify requires a session id (nonblank, not a flag)");
      notifyTo = args.shift().trim();
    }
    else if (flag === "--require-binary-env") {
      if (!/^[A-Z][A-Z0-9_]*$/u.test(args[0] ?? "")) throw usageFailure("--require-binary-env requires an uppercase variable name");
      const name = args.shift();
      if (requiredBinaryEnv.includes(name)) throw usageFailure(`duplicate binary prerequisite: ${name}`);
      requiredBinaryEnv.push(name);
    }
    else throw usageFailure("invalid launcher option");
  }
  if (args[0] === "--") args.shift();
  if ((nextOwner === undefined) !== (nextAction === undefined)) throw usageFailure("--next-owner and --next-action must be supplied together");
  const nextTransition = nextOwner === undefined ? undefined : { owner: nextOwner, action: nextAction };
  if ((mode === "full" && args.length) || (mode === "focused" && !args.length)) throw usageFailure("full takes no command; focused requires -- COMMAND ARGS");
  if (notifyTo) validateNotification({ notifyTo, owner: process.env.TERMAL_SESSION_ID, root: repository }, process.env);
  const stages = mode === "full" ? requiredStages()
    : [{ name: "focused", kind: commandKind(args[0], args.slice(1)), command: args[0], args: args.slice(1) }];
  const runDir = await createRun({ stages, notifyTo, requiredBinaryEnv, full: mode === "full", detached: detach, item, nextTransition, input, requestMessageId, selectInput: input === undefined });
  if (!detach) { await finish(runDir, { foregroundReceipt: true }); return; }
  try { await startDetached(runDir); }
  catch (error) { throw Object.assign(error, { runDir,
    safeCompletionText: error.safeCompletionText ?? "worker-startup-failed", launcherLog: join(runDir, "launcher.log") }); }
}

// Select once before immutable request creation. A failed capture must not
// turn an unavailable repository into a plain run; only known dirt does.
export function selectDefaultInput(root, env = process.env, status = captureCommitInputStatus(root, env)) {
  return commitInputStatusClean(status) ? "commit" : undefined;
}

// Node resolves this module's own path through links (macOS temp paths run
// through /var -> /private/var), so resolve the invoked path the same way.
if (process.argv[1] && namedIfSlow("launcher entry", () => realpathSync(process.argv[1])) === script) {
  main(process.argv.slice(2)).catch(async (error) => {
    if (error.runDir) {
      if (error.reason === "input-capture-failed"
          || ["own-run-registration-unconfirmed", "test-run-wait-refused", "test-run-wait-unconfirmed"].includes(error.safeCompletionText)) {
        try { process.stdout.write(await summarize(error.runDir)); } catch { /* the artifact locator remains available */ }
      }
      process.stderr.write(`FAIL launcher: ${error.safeCompletionText ?? error.reason ?? "request-or-runtime-failed"}\nresults: ${join(error.runDir, "results.json")}\n`);
      if (error.launcherLog) process.stderr.write(`launcher.log: ${error.launcherLog}\n`);
      if (error.workerDiagnosticLog) process.stderr.write(`worker-diagnostics: ${error.workerDiagnosticLog}\n`);
      else if (error.workerDiagnosticMissing) process.stderr.write("worker-diagnostics: unavailable\n");
      if (error.retry === "notify") process.stderr.write(`retry: notify ${quote(error.runDir)}\n`);
    } else console.error(`FAIL launcher: ${error.safeCompletionText ?? "request-or-runtime-failed"}`);
    process.exitCode = 1;
  }).finally(async () => {
    // A warning still on its way out, including one a watcher thread is
    // writing, gets at most the bound before the process ends.
    endWithinWarningBound();
    await warningSink.flush();
  });
}

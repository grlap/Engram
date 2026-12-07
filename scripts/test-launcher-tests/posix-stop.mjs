import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { closeSync, existsSync, openSync, readdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { EventEmitter, once } from "node:events";
import { basename, dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { hasOpenRegularLogInLsof, inspectDarwinProcessGroup, inspectLinuxProcessGroup, linuxProcMountIsUnfiltered, parseDarwinPsRows, parseLinuxProcStat, parseLinuxSelfNsPids, posixGroupExitOptions, posixStopProtocol, requestStop, runPosixCommand, startDarwinProcessGroupWitness, startLinuxProcessGroupWitness, stopController, validatePosixCleanupReceipt, waitForPosixGroupExit } from "../launcher-stop.mjs";
import { createRun, executeRun, notifyRun } from "../test-launcher.mjs";
import { asOneOperation, warningSink } from "../operation-warning.mjs";

export function registerPosixStopTests(support) {
  const { env, launcher, stage, json, logPath, repository, copyLauncher, directoryBytes, parkingBroker } = support;
test("POSIX absence observation requires ESRCH, including after Darwin EPERM", async () => {
  let clock = 0, calls = 0;
  const options = { now: () => clock, sleep: async (ms) => { clock += ms; }, timeoutMs: 50 };
  await waitForPosixGroupExit(123, { ...options, probe() {
    calls += 1;
    throw Object.assign(new Error("group probe"), { code: calls < 3 ? "EPERM" : "ESRCH" });
  } });
  assert.equal(calls, 3);
  clock = 0;
  await assert.rejects(waitForPosixGroupExit(123, { ...options,
    probe() { throw Object.assign(new Error("not absent"), { code: "EPERM" }); },
  }), /disappearance is unconfirmed/u);
  await assert.rejects(waitForPosixGroupExit(123, { ...options,
    probe() { throw Object.assign(new Error("bad probe"), { code: "EACCES" }); },
  }), { code: "EACCES" });
});

test("POSIX group confirmation waits the shared minute and names itself once after ten seconds", async (t) => {
  const warnings = [];
  t.mock.method(warningSink, "write", (text) => { warnings.push(text); });
  let clock = 0;
  const options = { now: () => clock, sleep: async (ms) => { clock += ms; } };
  // A group that clears at forty seconds is confirmed, with one warning.
  await waitForPosixGroupExit(123, { ...options, probe() {
    throw Object.assign(new Error("group probe"), { code: clock < 40_000 ? "EPERM" : "ESRCH" });
  } });
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /^warning: process group cleanup confirmation is still running after 10 seconds; attempt=\d+\/\d+; elapsed_ms=10000\n$/u);
  // One that never clears is unconfirmed only after the minute, still warned once.
  clock = 0;
  warnings.length = 0;
  await assert.rejects(waitForPosixGroupExit(123, { ...options,
    probe() { throw Object.assign(new Error("not absent"), { code: "EPERM" }); },
  }), /disappearance is unconfirmed/u);
  assert.ok(clock >= 60_000, `${clock}`);
  assert.equal(warnings.length, 1);
});

test("POSIX normal-exit group confirmation waits past 60s with one warning unless stopped", async (t) => {
  const warnings = [];
  t.mock.method(warningSink, "write", (text) => { warnings.push(text); });
  let clock = 0;
  let onStop = null;
  const control = {
    register(callback) {
      onStop = callback;
      return () => { onStop = null; };
    },
  };
  const normalOptions = posixGroupExitOptions({
    stopped: false,
    proof: { stopped: false, startTimeTicks: "100" },
    groupToken: "tok-1",
    control,
    platform: "linux",
  });
  assert.equal(normalOptions.timeoutMs, Number.POSITIVE_INFINITY);
  assert.equal(normalOptions.helperStartTimeTicks, 100n);
  assert.equal(normalOptions.groupToken, "tok-1");
  assert.equal(normalOptions.control, control);
  // Darwin with canonical private stage log path enables unbounded normal-exit confirmation.
  const darwinNormalOptions = posixGroupExitOptions({
    stopped: false,
    proof: { stopped: false },
    logPath: "/private/tmp/run-1/focused.log",
    control,
    platform: "darwin",
  });
  assert.equal(darwinNormalOptions.timeoutMs, Number.POSITIVE_INFINITY);
  assert.equal(darwinNormalOptions.logPath, "/private/tmp/run-1/focused.log");
  assert.equal(darwinNormalOptions.control, control);
  // Where group identity cannot be established, keep the bounded 60s unconfirmed fallback.
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, startTimeTicks: "100" }, groupToken: "tok-1", control, platform: "darwin" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: true, proof: { stopped: false }, logPath: "/private/tmp/run-1/focused.log", control, platform: "darwin" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, terminationError: "EPERM" }, logPath: "/private/tmp/run-1/focused.log", control, platform: "darwin" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false }, logPath: "/private/tmp/run-1/focused.log", groupProbe: () => {}, control, platform: "darwin" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false }, groupToken: "tok-1", control, platform: "linux" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, startTimeTicks: "100" }, control, platform: "linux" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, startTimeTicks: "100" }, groupToken: "tok-1", groupProbe: () => {}, control, platform: "linux" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: true, proof: { stopped: false, startTimeTicks: "100" }, groupToken: "tok-1", control, platform: "linux" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: true, startTimeTicks: "100" }, groupToken: "tok-1", control, platform: "linux" }).timeoutMs, 60_000);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, startTimeTicks: "100", terminationError: "EPERM" }, groupToken: "tok-1", control, platform: "linux" }).timeoutMs, 60_000);
  const explicitInfinityOptions = posixGroupExitOptions({ stopped: false, proof: { stopped: false }, groupExitTimeoutMs: Number.POSITIVE_INFINITY, control, platform: "darwin" });
  assert.equal(explicitInfinityOptions.control, control);
  assert.equal(explicitInfinityOptions.stopTimeoutMs, Number.POSITIVE_INFINITY);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false }, groupExitTimeoutMs: Number.POSITIVE_INFINITY, groupExitStopTimeoutMs: 60_000, control, platform: "darwin" }).stopTimeoutMs, 60_000);
  assert.equal(normalOptions.stopTimeoutMs, undefined);
  assert.equal(posixGroupExitOptions({ stopped: false, proof: { stopped: false, startTimeTicks: "100" }, groupToken: "tok-1", groupExitTimeoutMs: 500, control, platform: "linux" }).timeoutMs, 500);
  assert.throws(() => posixGroupExitOptions({ groupExitTimeoutMs: Number.NaN }), RangeError);
  assert.throws(() => posixGroupExitOptions({ groupExitTimeoutMs: -1 }), RangeError);
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.NaN,
    probe() { throw Object.assign(new Error("gone"), { code: "ESRCH" }); },
  }), RangeError);

  // Normal exit: still confirms after 90 simulated seconds, with one 10s warning.
  await waitForPosixGroupExit(123, {
    ...normalOptions,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() { throw Object.assign(new Error("group probe"), { code: clock < 90_000 ? "EPERM" : "ESRCH" }); },
  });
  assert.ok(clock >= 90_000, `${clock}`);
  assert.equal(warnings.length, 1);
  assert.equal(onStop, null, "control callback is unregistered after confirmation");

  // Stop arriving during normal-exit confirmation starts the 60s stop budget from that stop.
  clock = 0;
  warnings.length = 0;
  let stopFired = false;
  await assert.rejects(waitForPosixGroupExit(123, {
    ...normalOptions,
    now: () => clock,
    sleep: async (ms) => {
      clock += ms;
      if (!stopFired && clock >= 70_000) {
        stopFired = true;
        onStop?.();
      }
    },
    probe() {
      // Finite scripted transition past the 130s stop cutoff prevents an
      // unbounded microtask loop if stop deadline installation ever regresses.
      throw Object.assign(new Error("still present"), { code: clock < 200_000 ? "EPERM" : "ESRCH" });
    },
  }), /disappearance is unconfirmed/u);
  assert.equal(clock, 130_000);
  assert.equal(warnings.length, 1);
  assert.equal(onStop, null, "control callback is unregistered after rejection");

  // A stop already latched during the helper phase is replayed when post-exit
  // confirmation registers with an explicit Infinity override.
  const latchedControl = stopController(".", { runId: "test-00000000-0000-0000-0000-000000000001", stopProtocol: posixStopProtocol }, {
    readIntent: () => ({ id: "stop-1", actor: "tester", reason: "already stopped" }),
  });
  try {
    let helperStopped = false;
    const unregisterHelper = latchedControl.register(() => { helperStopped = true; });
    assert.equal(helperStopped, true);
    unregisterHelper();
    clock = 0;
    await assert.rejects(waitForPosixGroupExit(123, {
      timeoutMs: Number.POSITIVE_INFINITY,
      control: latchedControl,
      now: () => clock,
      sleep: async (ms) => { clock += ms; },
      probe() {
        throw Object.assign(new Error("still present"), { code: clock < 100_000 ? "EPERM" : "ESRCH" });
      },
    }), /disappearance is unconfirmed/u);
    assert.equal(clock, 60_000);
  } finally {
    latchedControl.close();
  }
});

test("POSIX Linux /proc witness distinguishes unreaped zombies, reused PGIDs, and live or unreadable entries", async (t) => {
  const warnings = [];
  t.mock.method(warningSink, "write", (text) => { warnings.push(text); });
  const statLine = (pid, comm, state, pgrp, numThreads = 1, { session = pgrp, startTimeTicks = 100 } = {}) =>
    `${pid} (${comm}) ${state} 1 ${pgrp} ${session} 0 -1 0 0 0 0 0 0 0 0 0 20 0 ${numThreads} 0 ${startTimeTicks}`;
  const unfilteredMount = "24 1 0:5 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n";
  const hidePidMount = "24 1 0:5 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw,hidepid=2\n";
  const hidePidZeroMount = "24 1 0:5 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw,hidepid=0\n";
  const stackedMount = `${hidePidMount}${unfilteredMount}`;
  const pidOvermount = `${unfilteredMount}25 24 0:6 / /proc/42 rw - tmpfs tmpfs rw\n`;
  const statOvermount = `${unfilteredMount}26 24 0:6 / /proc/42/stat ro - tmpfs tmpfs ro\n`;
  const callerPid = 500;
  const helperStartTimeTicks = 100n;
  const groupToken = "tok-1";
  const matchingEnviron = `PATH=/usr/bin\0ENGRAM_POSIX_GROUP_TOKEN=${groupToken}\0`;
  const selfStatus = `Name:\tnode\nNSpid:\t${callerPid}\n`;
  const nestedSelfStatus = `Name:\tnode\nNSpid:\t${callerPid}\t${callerPid}\n`;
  const matchingSelf = { callerPid, helperStartTimeTicks, groupToken, readLink: () => String(callerPid) };

  assert.deepEqual(parseLinuxProcStat(statLine(42, "my (tricky) proc", "Z", 123, 1, { startTimeTicks: 105 })), {
    pid: 42, state: "Z", pgrp: 123, session: 123, numThreads: 1, startTimeTicks: 105n,
  });
  assert.deepEqual(parseLinuxProcStat(statLine(2, "kthreadd", "S", 0, 1, { startTimeTicks: 0 })), {
    pid: 2, state: "S", pgrp: 0, session: 0, numThreads: 1, startTimeTicks: 0n,
  });
  assert.equal(parseLinuxProcStat("malformed"), null);
  assert.deepEqual(parseLinuxSelfNsPids(selfStatus), [callerPid]);
  assert.deepEqual(parseLinuxSelfNsPids(nestedSelfStatus), [callerPid, callerPid]);
  assert.equal(parseLinuxSelfNsPids("NSpid:\t0x1f\n"), null);
  assert.equal(parseLinuxSelfNsPids("Name:\tnode\n"), null);
  assert.equal(linuxProcMountIsUnfiltered(unfilteredMount), true);
  assert.equal(linuxProcMountIsUnfiltered(hidePidZeroMount), true);
  assert.equal(linuxProcMountIsUnfiltered(hidePidMount), false);
  assert.equal(linuxProcMountIsUnfiltered(stackedMount), false);
  assert.equal(linuxProcMountIsUnfiltered(pidOvermount), false);
  assert.equal(linuxProcMountIsUnfiltered(statOvermount), false);
  assert.equal(linuxProcMountIsUnfiltered(""), false);

  // Missing helper start time refuses generation-blind matching.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    callerPid,
    readLink: () => String(callerPid),
    readdir: () => ["42"],
    readText: (path) => (path.endsWith("/self/status") ? selfStatus : unfilteredMount),
  }), { status: "unsupported", reason: "missing-helper-start-time" });

  // Unreaped zombies cannot prove quiescence from userspace /proc scans, so preserve the bounded fallback;
  // unrelated kernel threads (pgrp=0) and exiting tasks (numThreads=0) in other groups are ignored.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["self", "2", "42", "77", "99"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/2/stat")) return statLine(2, "kthreadd", "S", 0, 1, { startTimeTicks: 0 });
      if (path.endsWith("/42/stat")) return statLine(42, "helper child", "Z", 123, 1, { startTimeTicks: 105 });
      if (path.endsWith("/77/stat")) return statLine(77, "exiting-other", "X", 888, 0, { startTimeTicks: 105 });
      return statLine(99, "other", "S", 999, 1, { startTimeTicks: 105 });
    },
  }), { status: "unsupported", reason: "unreaped-zombies-unconfirmed" });
  // Reused leader PID (even when a lower-numbered child appears earlier in /proc) proves original group disappeared.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42", "123"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/42/stat")) return statLine(42, "replacement-child", "S", 123, 1, { startTimeTicks: 251 });
      return statLine(123, "replacement-leader", "S", 123, 1, { startTimeTicks: 250 });
    },
  }), { status: "reused", reason: "leader-pid-reused" });
  // Group member in a different session or older than the helper proves numeric PGID reuse.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      return statLine(42, "other-session", "S", 123, 1, { session: 900, startTimeTicks: 250 });
    },
  }), { status: "reused", reason: "session-mismatch" });
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      return statLine(42, "older-proc", "S", 123, 1, { session: 123, startTimeTicks: 50 });
    },
  }), { status: "reused", reason: "older-start-time" });
  // Mismatched /proc/self symlink, ancestor PID namespace (even with equal numeric PID), or unreadable status report unsupported.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    callerPid,
    helperStartTimeTicks,
    readLink: () => "9999",
    readdir: () => ["42"],
    readText: (path) => (path.endsWith("/self/mountinfo") ? unfilteredMount : statLine(42, "dead", "Z", 123, 1)),
  }), { status: "unsupported", reason: "pid-namespace-mismatch" });
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return nestedSelfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      return statLine(42, "dead", "Z", 123, 1);
    },
  }), { status: "unsupported", reason: "pid-namespace-unverified" });
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) throw Object.assign(new Error("denied"), { code: "EACCES" });
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      return statLine(42, "dead", "Z", 123, 1);
    },
  }), { status: "unsupported", reason: "self-status-unavailable" });
  // Stacked /proc mounts report unsupported rather than guessing mount order.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return stackedMount;
      return statLine(42, "dead", "Z", 123, 1);
    },
  }), { status: "unsupported", reason: "filtered-or-ambiguous-procfs" });
  // Mount covering /proc/<pid> or /proc/<pid>/stat reports unsupported.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42", "43"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return pidOvermount;
      return statLine(43, "dead", "Z", 123, 1);
    },
  }), { status: "unsupported", reason: "filtered-or-ambiguous-procfs" });
  // A zombie leader with surviving sibling threads (numThreads > 1) is still live when positively anchored.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/42/environ")) return matchingEnviron;
      return statLine(42, "defunct-leader", "Z", 123, 2);
    },
  }), { status: "live" });
  // Leaderless live group without the inherited group token (e.g. a replacement group whose new
  // session leader already exited) reports unsupported so the wait uses the bounded fallback.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/42/environ")) return "PATH=/usr/bin\0ENGRAM_POSIX_GROUP_TOKEN=other-token\0";
      return statLine(42, "replacement-orphan", "S", 123, 1, { startTimeTicks: 250 });
    },
  }), { status: "unsupported", reason: "unverified-leaderless-group" });
  // A live process that disappears between reading /stat and /environ is treated as transient unknown.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/42/environ")) throw Object.assign(new Error("gone"), { code: "ENOENT" });
      return statLine(42, "exiting-now", "S", 123, 1, { startTimeTicks: 105 });
    },
  }), { status: "unknown" });
  // hidepid=2 procfs mount reports unsupported rather than trusting a filtered view.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return hidePidMount;
      return statLine(42, "dead", "Z", 123, 1);
    },
  }), { status: "unsupported", reason: "filtered-or-ambiguous-procfs" });
  // Refused /proc directory listing reports unsupported rather than unknown.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => { throw Object.assign(new Error("denied"), { code: "EACCES" }); },
    readText: (path) => (path.endsWith("/self/status") ? selfStatus : unfilteredMount),
  }), { status: "unsupported", reason: "procfs-unreadable" });
  // Live member (anchored by inherited group token) or unreadable /proc entry never reports zombies-only.
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42", "43"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/43/environ")) return matchingEnviron;
      return path.endsWith("/42/stat") ? statLine(42, "dead", "Z", 123, 1) : statLine(43, "alive", "S", 123, 1);
    },
  }), { status: "live" });
  assert.deepEqual(inspectLinuxProcessGroup(123, {
    ...matchingSelf,
    readdir: () => ["42", "43"],
    readText: (path) => {
      if (path.endsWith("/self/status")) return selfStatus;
      if (path.endsWith("/self/mountinfo")) return unfilteredMount;
      if (path.endsWith("/42/stat")) return statLine(42, "dead", "Z", 123, 1);
      throw Object.assign(new Error("denied"), { code: "EACCES" });
    },
  }), { status: "unsupported", reason: "procfs-entry-unreadable" });

  for (const badInterval of [Number.NaN, Number.POSITIVE_INFINITY, -1]) {
    await assert.rejects(waitForPosixGroupExit(123, {
      inspectIntervalMs: badInterval,
      probe() { throw Object.assign(new Error("gone"), { code: "ESRCH" }); },
    }), RangeError);
  }

  // Subthreshold unknown bursts separated by a positive live scan reset the
  // inconclusive counter and never restore a 60s cutoff (ESRCH at 90s succeeds).
  let clock = 0;
  let polls = 0;
  let witnessCalls = 0;
  await waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      polls += 1;
      // Inject an EPERM at 25ms to confirm throttling is preserved across EPERM.
      if (clock === 25) throw Object.assign(new Error("perm"), { code: "EPERM" });
      if (clock >= 90_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup() {
      witnessCalls += 1;
      // Three unknowns, then positive live (resets), then three more unknowns, then live.
      if ((witnessCalls >= 1 && witnessCalls <= 3) || (witnessCalls >= 5 && witnessCalls <= 7)) {
        return { status: "unknown" };
      }
      return { status: "live" };
    },
  });
  assert.equal(clock, 90_000);
  assert.ok(polls > witnessCalls, `expected throttled witness calls (${witnessCalls}) < probe polls (${polls})`);

  // A transient unsupported scan clears its witness fallback once positive live identity returns,
  // allowing normal completion past 60s, while an explicit stop deadline is never cleared by live scans.
  clock = 0;
  witnessCalls = 0;
  await waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 90_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup() {
      witnessCalls += 1;
      return witnessCalls === 1
        ? { status: "unsupported", reason: "procfs-entry-unreadable" }
        : { status: "live" };
    },
  });
  assert.equal(clock, 90_000);
  clock = 0;
  let stopCallback = null;
  let stopSent = false;
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    control: {
      register(callback) { stopCallback = callback; return () => { stopCallback = null; }; },
    },
    now: () => clock,
    sleep: async (ms) => {
      clock += ms;
      if (!stopSent && clock >= 10_000) {
        stopSent = true;
        stopCallback?.();
      }
    },
    probe() {
      if (clock >= 200_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => (clock < 500
      ? { status: "unsupported", reason: "procfs-entry-unreadable" }
      : { status: "live" }),
  }), /^Error: owned POSIX process group disappearance is unconfirmed$/u);
  assert.equal(clock, 70_000);

  // Repeated inconclusive (`unknown` or `absent`) scans switch to the bounded 60s fallback instead of waiting forever.
  for (const status of ["unknown", "absent"]) {
    clock = 0;
    await assert.rejects(waitForPosixGroupExit(123, {
      timeoutMs: Number.POSITIVE_INFINITY,
      inspectIntervalMs: 250,
      now: () => clock,
      sleep: async (ms) => { clock += ms; },
      probe() {
        if (clock >= 100_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
      },
      inspectGroup: () => ({ status }),
    }), /disappearance is unconfirmed \(POSIX group witness unsupported: witness-inconclusive\)/u);
    assert.equal(clock, 60_750);
  }

  // Slow teardown (400ms, past inspectIntervalMs) still succeeds via ESRCH throughout the fallback budget.
  clock = 0;
  await waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 400) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => ({ status: "unsupported", reason: "filtered-or-ambiguous-procfs" }),
  });
  assert.equal(clock, 400);

  // Persistent lingering group under unsupported procfs (both probe success and EPERM) falls back to the 60s budget
  // and reports the unsupported reason, with finite scripted ESRCH fallback so a regression never spins forever.
  for (const probeMode of ["ok", "EPERM"]) {
    clock = 0;
    await assert.rejects(waitForPosixGroupExit(123, {
      timeoutMs: Number.POSITIVE_INFINITY,
      inspectIntervalMs: 250,
      now: () => clock,
      sleep: async (ms) => { clock += ms; },
      probe() {
        if (clock >= 100_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
        if (probeMode === "EPERM") throw Object.assign(new Error("perm"), { code: "EPERM" });
      },
      inspectGroup: () => ({ status: "unsupported", reason: "filtered-or-ambiguous-procfs" }),
    }), /disappearance is unconfirmed \(POSIX group witness unsupported: filtered-or-ambiguous-procfs\)/u);
    assert.equal(clock, 60_000);
  }

  // Late unsupported observation after 70s of verified live teardown grants the full 60s fallback from now().
  clock = 0;
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 200_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => (clock < 70_000
      ? { status: "live" }
      : { status: "unsupported", reason: "unverified-leaderless-group" }),
  }), /disappearance is unconfirmed \(POSIX group witness unsupported: unverified-leaderless-group\)/u);
  assert.equal(clock, 130_000);

  // Proof of numeric PID/PGID reuse resolves immediately (including when another UID's replacement group returns EPERM).
  for (const probeMode of ["ok", "EPERM"]) {
    clock = 0;
    await waitForPosixGroupExit(123, {
      timeoutMs: Number.POSITIVE_INFINITY,
      inspectIntervalMs: 250,
      now: () => clock,
      sleep: async (ms) => { clock += ms; },
      probe() {
        if (probeMode === "EPERM") throw Object.assign(new Error("perm"), { code: "EPERM" });
      },
      inspectGroup: () => ({ status: "reused", reason: "leader-pid-reused" }),
    });
    assert.equal(clock, 0);
  }

  // Stalled off-loop witness keeps at most one scan in flight, releases its
  // retained handle on settlement, and bounds the stall at stopTimeoutMs.
  clock = 0;
  let stalledScanCalls = 0;
  let stalledReleased = 0;
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 100_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => {
      stalledScanCalls += 1;
      return { promise: new Promise(() => {}), release: () => { stalledReleased += 1; } };
    },
  }), /disappearance is unconfirmed \(POSIX group witness unsupported: witness-stalled\)/u);
  assert.equal(stalledScanCalls, 1, "at most one off-loop witness scan is outstanding");
  assert.equal(stalledReleased, 1, "stalled witness handle is released on timeout settlement");
  assert.equal(clock, 60_000);

  // ESRCH releases a stalled off-loop witness immediately without waiting for it.
  clock = 0;
  let esrchReleased = 0;
  await waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 500) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => ({ promise: new Promise(() => {}), release: () => { esrchReleased += 1; } }),
  });
  assert.equal(clock, 500);
  assert.equal(esrchReleased, 1, "stalled witness handle is released on ESRCH");

  // Stop arriving at 100ms before a later scan stalls at 250ms wins at 5100ms
  // (earlier than the 5250ms stall bound) with the plain stop-unconfirmed error
  // and releases the stalled witness handle.
  clock = 0;
  let stalledStop = null;
  let firedStalledStop = false;
  let stopScanCalls = 0;
  let stopScanReleased = 0;
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    stopTimeoutMs: 5_000,
    inspectIntervalMs: 250,
    control: {
      register(callback) { stalledStop = callback; return () => { stalledStop = null; }; },
    },
    now: () => clock,
    sleep: async (ms) => {
      clock += ms;
      if (!firedStalledStop && clock >= 100) {
        firedStalledStop = true;
        stalledStop?.();
      }
    },
    probe() {
      if (clock >= 100_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => {
      stopScanCalls += 1;
      if (stopScanCalls === 1) return { status: "live" };
      return { promise: new Promise(() => {}), release: () => { stopScanReleased += 1; } };
    },
  }), /^Error: owned POSIX process group disappearance is unconfirmed$/u);
  assert.equal(clock, 5_100);
  assert.equal(stopScanReleased, 1, "stalled witness handle is released when stop deadline expires");

  // Subprocess Linux witness boots ESM, imports inspectLinuxProcessGroup, and
  // returns deterministic missing-helper-start-time without scanning host procfs
  // (keepAlive keeps the IPC handle referenced during the isolated boot test;
  // production callers keep keepAlive=false so the subprocess stays unreffed).
  const witnessHandle = startLinuxProcessGroupWitness(123, { groupToken: "tok-1", keepAlive: true });
  try {
    const witnessResult = await witnessHandle.promise;
    assert.deepEqual(witnessResult, { status: "unsupported", reason: "missing-helper-start-time" });
  } finally {
    witnessHandle.release();
  }

  // Persistent unreaped zombies never falsely confirm cleanup; they keep the bounded unconfirmed fallback.
  clock = 0;
  await assert.rejects(waitForPosixGroupExit(123, {
    timeoutMs: Number.POSITIVE_INFINITY,
    inspectIntervalMs: 250,
    now: () => clock,
    sleep: async (ms) => { clock += ms; },
    probe() {
      if (clock >= 100_000) throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
    inspectGroup: () => ({ status: "unsupported", reason: "unreaped-zombies-unconfirmed" }),
  }), /disappearance is unconfirmed \(POSIX group witness unsupported: unreaped-zombies-unconfirmed\)/u);
  assert.equal(clock, 60_000);
});

test("POSIX Darwin /bin/ps + lsof witness distinguishes live anchored groups, post-reap reused leaders, zombies, and cancellation", async () => {
  const logPath = "/private/var/folders/ab/run 1/focused.log";
  const sampleTable = [
    "  0   0 R",
    "  1   1 Ss",
    "123 123 S+",
    "456 123 S",
  ].join("\n");
  assert.deepEqual(parseDarwinPsRows(sampleTable), [
    { pid: 0, pgid: 0, stat: "R" },
    { pid: 1, pgid: 1, stat: "Ss" },
    { pid: 123, pgid: 123, stat: "S+" },
    { pid: 456, pgid: 123, stat: "S" },
  ]);
  assert.equal(parseDarwinPsRows(`${sampleTable}\nmalformed row\n`), null);

  // Structured lsof -F pftn matches exact canonical regular log file on numeric FDs only (handles spaces in path).
  const matchingLsof = `p456\nfcwd\ntDIR\nn${logPath}\nf1w\ntREG\nn${logPath}\n`;
  assert.deepEqual(hasOpenRegularLogInLsof(matchingLsof, new Set([456]), logPath), {
    matched: true, seenCount: 1, malformed: false,
  });
  // cwd, non-REG (e.g. PIPE), or path suffix mismatch never count as a live log anchor.
  assert.deepEqual(hasOpenRegularLogInLsof(`p456\nfcwd\ntREG\nn${logPath}\nf1w\ntPIPE\nn${logPath}\nf2w\ntREG\nn${logPath}.extra\n`, new Set([456]), logPath), {
    matched: false, seenCount: 1, malformed: false,
  });
  assert.deepEqual(hasOpenRegularLogInLsof("garbage line\n", new Set([456]), logPath), {
    matched: false, seenCount: 0, malformed: true,
  });
  // Tolerate unexpected single-letter lsof fields after a valid PID header while preserving exact match semantics.
  assert.deepEqual(hasOpenRegularLogInLsof(`p456\ncnode\nf1w\ntREG\nn${logPath}\n`, new Set([456]), logPath), {
    matched: true, seenCount: 1, malformed: false,
  });

  // Missing log path refuses generation-blind matching.
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    readPsRows: async () => ({ ok: true, stdout: sampleTable }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "unsupported", reason: "missing-log-path" });

  // Unavailable /bin/ps or /usr/sbin/lsof reports unsupported; empty ps output reports unknown.
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: false, code: "ENOENT" }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "unsupported", reason: "ps-unavailable" });
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: "" }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "unknown" });

  // Absent group when other processes exist.
  assert.deepEqual(await inspectDarwinProcessGroup(999, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: sampleTable }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "absent" });

  // Post-reap presence of pid === pgid && pgid === pgid unconditionally proves PID/PGID reuse (no lstart ambiguity).
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: sampleTable }),
    readOpenFiles: async () => { throw new Error("should not call lsof after post-reap leader PID reuse"); },
  }), { status: "reused", reason: "leader-pid-reused" });

  // Unreaped zombies never falsely confirm disappearance.
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: "1 1 Ss\n456 123 Z+\n" }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "unsupported", reason: "unreaped-zombies-unconfirmed" });

  // Leaderless live member holding the run's private 0600 log fd confirms live;
  // missing log fd falls back; vanished PID or malformed lsof is transient unknown; missing lsof is unsupported.
  const leaderlessTable = "1 1 Ss\n456 123 S\n";
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: leaderlessTable }),
    readOpenFiles: async () => ({ ok: true, stdout: matchingLsof }),
  }), { status: "live" });
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: leaderlessTable }),
    readOpenFiles: async () => ({ ok: true, stdout: "p456\nf1w\ntREG\nn/dev/null\n" }),
  }), { status: "unsupported", reason: "unverified-leaderless-group" });
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: leaderlessTable }),
    readOpenFiles: async () => ({ ok: true, stdout: "" }),
  }), { status: "unknown" });
  assert.deepEqual(await inspectDarwinProcessGroup(123, {
    logPath,
    readPsRows: async () => ({ ok: true, stdout: leaderlessTable }),
    readOpenFiles: async () => ({ ok: false, code: "ENOENT" }),
  }), { status: "unsupported", reason: "lsof-unavailable" });

  // Off-loop startDarwinProcessGroupWitness runs /bin/ps then /usr/sbin/lsof, cancels cleanly, and enforces output limit.
  const spawnCalls = [];
  const makeMockChild = () => {
    const child = new EventEmitter();
    child.stdout = new EventEmitter();
    child.stdout.destroyed = false;
    child.stdout.destroy = () => { child.stdout.destroyed = true; };
    child.exitCode = null;
    child.signalCode = null;
    child.unreffed = false;
    child.killedWith = null;
    child.unref = () => { child.unreffed = true; };
    child.kill = (sig) => { child.killedWith = sig; child.signalCode = sig; };
    return child;
  };
  const liveHandle = startDarwinProcessGroupWitness(123, {
    logPath,
    spawnProcess(bin, args) {
      spawnCalls.push([bin, args]);
      const child = makeMockChild();
      queueMicrotask(() => {
        if (bin === "/bin/ps") {
          child.stdout.emit("data", Buffer.from(leaderlessTable));
        } else {
          child.stdout.emit("data", Buffer.from(matchingLsof));
        }
        child.exitCode = 0;
        child.emit("close", 0, null);
      });
      return child;
    },
  });
  assert.deepEqual(await liveHandle.promise, { status: "live" });
  assert.equal(spawnCalls.length, 2);
  assert.deepEqual(spawnCalls[0], ["/bin/ps", ["-A", "-o", "pid=,pgid=,stat="]]);
  assert.deepEqual(spawnCalls[1], ["/usr/sbin/lsof", ["-n", "-P", "-F", "pftn", "-p", "456"]]);

  // Releasing an in-flight stage-1 Darwin witness kills it and never spawns lsof.
  let stage1Child = null;
  let cancelSpawnCount = 0;
  const cancelHandle = startDarwinProcessGroupWitness(123, {
    logPath,
    spawnProcess() {
      cancelSpawnCount += 1;
      stage1Child = makeMockChild();
      return stage1Child;
    },
  });
  cancelHandle.release();
  assert.deepEqual(await cancelHandle.promise, { status: "unknown" });
  assert.equal(cancelSpawnCount, 1);
  assert.equal(stage1Child.killedWith, "SIGKILL");
  assert.equal(stage1Child.stdout.destroyed, true);
  assert.equal(stage1Child.unreffed, true);

  // Oversized witness stdout terminates the child and returns unknown.
  let oversizedChild = null;
  const limitHandle = startDarwinProcessGroupWitness(123, {
    logPath,
    maxBytes: 16,
    spawnProcess() {
      oversizedChild = makeMockChild();
      queueMicrotask(() => {
        oversizedChild.stdout.emit("data", Buffer.alloc(32, 0x41));
      });
      return oversizedChild;
    },
  });
  assert.deepEqual(await limitHandle.promise, { status: "unknown" });
  assert.equal(oversizedChild.killedWith, "SIGKILL");
  assert.equal(oversizedChild.stdout.destroyed, true);
});

test("POSIX cleanup receipt validator accepts legitimate proofs and rejects malformed shapes", () => {
  const base = { protocol: posixStopProtocol, pid: 42, cleanupStarted: true, stopped: false, code: 0, signal: null };
  assert.deepEqual(validatePosixCleanupReceipt(base, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: false });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, startTimeTicks: "123456" }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: false });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, code: 255 }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: false });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, code: null, signal: "SIGTERM" }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: false });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, stopped: true, code: null, signal: null }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: false });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, code: null, signal: null, error: "spawn ENOENT" }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: true });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, code: -2, signal: null, error: "spawn ENOENT" }, 42, { code: null, signal: "SIGKILL" }),
    { hasTerminationError: false, hasError: true });
  assert.deepEqual(validatePosixCleanupReceipt({ ...base, terminationError: "EPERM" }, 42, { code: 1, signal: null }),
    { hasTerminationError: true, hasError: false });
  for (const [bad, outcome] of [
    [null, { code: null, signal: "SIGKILL" }],
    [{ ...base, stopped: "yes" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, startTimeTicks: 123456 }, { code: null, signal: "SIGKILL" }],
    [{ ...base, startTimeTicks: "" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, startTimeTicks: "-1" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, startTimeTicks: "12x" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: -1, signal: null }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: 256, signal: null }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: 0, signal: "SIGTERM" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: null, signal: "SIGBOGUS" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: null, signal: "not-a-signal" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, code: null, signal: null }, { code: null, signal: "SIGKILL" }],
    [{ ...base, terminationError: false }, { code: null, signal: "SIGKILL" }],
    [{ ...base, terminationError: "EPERM" }, { code: null, signal: "SIGKILL" }],
    [{ ...base, error: "" }, { code: null, signal: "SIGKILL" }],
  ]) {
    assert.throws(() => validatePosixCleanupReceipt(bad, 42, outcome), /receipt is unconfirmed/u);
  }
});

test("POSIX group confirmation inside a named operation, such as a preflight, is named once, by that operation", async (t) => {
  const warnings = [];
  t.mock.method(warningSink, "write", (text) => { warnings.push(text); });
  let clock = 0;
  const now = () => clock;
  await asOneOperation("fixture preflight", () => waitForPosixGroupExit(123, { now,
    sleep: async (ms) => { clock += ms; },
    probe() { throw Object.assign(new Error("group probe"), { code: clock < 40_000 ? "EPERM" : "ESRCH" }); },
  }), { now });
  assert.equal(warnings.length, 1, warnings.join(""));
  assert.match(warnings[0], /^warning: fixture preflight is still running after 10 seconds;/u);
});

if (["darwin", "linux"].includes(process.platform)) for (const full of [false, true]) {
  test(`POSIX detached ${full ? "full" : "focused"} stop cleans its group before notification`, async (t) => {
    await repository(async (root) => {
      const local = copyLauncher(root, (source) => {
        const changed = source
          .replace("if (request.full) {", "if (false) {")
          .replace("runPosixCommand(binary, args, {", "runPosixCommand(binary, args, { groupExitTimeoutMs: Number.POSITIVE_INFINITY, helperCloseTimeoutMs: Number.POSITIVE_INFINITY,");
        assert.ok(changed.includes("groupExitTimeoutMs: Number.POSITIVE_INFINITY"), "expected runPosixCommand override in copied launcher");
        return changed;
      });
      const module = await import(pathToFileURL(local).href);
      const broker = parkingBroker(t, root);
      let completion;
      try {
        assert.equal((await broker.next())[0], "listening");
        const termFile = join(root, ".git", "term-seen");
        const resistant = `process.on('SIGTERM', () => require('node:fs').writeFileSync(${JSON.stringify(termFile)}, 'term')); ${broker.parked}`;
        const parent = `const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(resistant)}],
          { detached: false, stdio: 'ignore' }); child.on('close', () => process.exit(0));`;
        writeFileSync(join(root, "mailbox"), `const fs = require('node:fs'), path = require('node:path');
          const message = process.argv[process.argv.indexOf('--message-file') + 1];
          const result = JSON.parse(fs.readFileSync(path.join(path.dirname(message), 'results.json'), 'utf8'));
          if (result.reason !== 'stopped' || !result.interrupted || !result.processCleanup.every(x => x.confirmed && x.activeProcesses === 0)) process.exitCode = 8;
          if (!fs.readFileSync(message, 'utf8').startsWith('INTERRUPTED ')) process.exitCode = 9;`);
        const runDir = await module.createRun({ root, full, detached: true, notifyTo: "fixture-parent",
          stages: [stage("first", "console.log('before stop')"), stage("parked", parent), stage("later", "throw Error('must not run')")] }, env);
        assert.equal(json(join(runDir, "request.json")).stopProtocol, posixStopProtocol);
        const connected = broker.next();
        const launched = await module.startDetached(runDir, env, () => {});
        launched.child.ref();
        completion = launched.completion;
        assert.equal((await Promise.race([connected, completion.then((value) => [JSON.stringify(value)])]))[0], "connected");
        const before = json(join(runDir, "results.json"));
        const firstLog = readFileSync(logPath(runDir, before.stages[0]));
        const cli = spawnSync(process.execPath, [local, "stop", basename(runDir), "--actor", "fixture-owner", "--reason", "superseded input"],
          { cwd: root, env, encoding: "utf8" });
        assert.equal(cli.status, 0, cli.stderr);
        assert.match(cli.stdout, /^Stop requested;/u);
        const stopped = await requestStop(basename(runDir), { root, actor: "second", reason: "duplicate" });
        assert.equal(stopped.duplicate, true);
        assert.equal(stopped.intent.actor, "fixture-owner");
        assert.equal((await completion).code, 1);
        const result = json(join(runDir, "results.json"));
        assert.deepEqual([result.state, result.reason, result.interrupted, result.exitCode], ["failed", "stopped", true, 1]);
        assert.deepEqual(result.stages.map(({ state }) => state), ["passed", "failed", "unrun"]);
        assert.deepEqual(result.stages[0], before.stages[0]);
        assert.deepEqual(readFileSync(logPath(runDir, result.stages[0])), firstLog);
        assert.ok(existsSync(termFile), "the same-group descendant handled TERM before KILL cleanup");
        assert.ok(result.processCleanup.every(({ method, scope, confirmed, activeProcesses }) =>
          method === posixStopProtocol && scope === "process-group" && confirmed && activeProcesses === 0));
        assert.equal(json(join(runDir, "notification.json")).ok, true);
        assert.equal(broker.release() === false, false, "the outside broker survives the group stop");
        const terminalBytes = directoryBytes(runDir);
        assert.equal((await requestStop(basename(runDir), { root, actor: "late", reason: "too late" })).terminal, true);
        assert.deepEqual(directoryBytes(runDir), terminalBytes);
      } finally {
        await broker.close();
        if (completion) await completion;
      }
    });
  });
}

if (["darwin", "linux"].includes(process.platform)) test("POSIX normal command exit cleans residual group members", async (t) => {
  await repository(async (root) => {
    const broker = parkingBroker(t, root);
    const runDir = await createRun({ root, detached: true, stages: [stage("unused")] }, env);
    const control = stopController(runDir, json(join(runDir, "request.json")));
    let pending;
    try {
      assert.equal((await broker.next())[0], "listening");
      const connected = broker.next();
      const source = `const child = require('node:child_process').spawn(process.execPath,
        ['-e', ${JSON.stringify(`${broker.parked} socket.once('connect', () => process.send('ready'));`)}], { detached: false, stdio: ['ignore','ignore','ignore','ipc'] });
        child.once('message', () => process.exit(0));`;
      pending = runPosixCommand(process.execPath, ["-e", source], { cwd: root, env,
        log: join(runDir, "normal.log"), runDir, control, groupExitTimeoutMs: Number.POSITIVE_INFINITY });
      const settledEarly = pending.then(
        (result) => { throw new Error(`runPosixCommand settled before descendant connected: ${JSON.stringify(result)}`); },
        (error) => { throw error; },
      );
      settledEarly.catch(() => {});
      assert.equal((await Promise.race([connected, settledEarly]))[0], "connected");
      const result = await pending;
      assert.equal(result.code, 0);
      assert.equal(result.stopped, false);
      assert.equal(result.cleanup.confirmed, true);
      assert.equal(result.cleanup.scope, "process-group");
      assert.equal(broker.release() === false, false);
    } finally { await broker.close(); if (pending) await pending.catch(() => {}); control.close(); }
  });
});

if (["darwin", "linux"].includes(process.platform)) for (const errorCode of ["EPERM", "EACCES"]) {
  test(`POSIX terminating ${errorCode} needs helper exit and group absence`, async () => {
    await repository(async (root) => {
      copyLauncher(root);
      const helper = join(root, "scripts", "launcher-process-group.mjs");
      writeFileSync(helper, readFileSync(helper, "utf8").replace("let child,", `
        const realKill = process.kill.bind(process);
        process.kill = (pid, signal) => { if (signal === 'SIGKILL') throw Object.assign(new Error('fixture signal error'), { code: ${JSON.stringify(errorCode)} }); return realKill(pid, signal); };
        let child,`));
      const module = await import(pathToFileURL(join(root, "scripts", "launcher-stop.mjs")).href);
      const runDir = await createRun({ root, detached: true, stages: [stage("unused")] }, env);
      const control = stopController(runDir, json(join(runDir, "request.json")));
      try {
        const pending = module.runPosixCommand(process.execPath, ["-e", ""], { cwd: root, env,
          log: join(runDir, "signal.log"), runDir, control, groupExitTimeoutMs: Number.POSITIVE_INFINITY });
        if (errorCode === "EPERM") {
          const result = await pending;
          assert.equal(result.code, 0);
          assert.equal(result.cleanup.confirmed, true);
          assert.equal(json(result.cleanup.receipt).terminationError, "EPERM", "the injected signal refusal occurred");
        } else await assert.rejects(pending, (error) => error.cleanupUnconfirmed === true);
      } finally { control.close(); }
    });
  });
}

if (process.platform === "darwin") test("POSIX Darwin real /bin/ps + lsof witness confirms live leaderless descendant holding stage log", async (t) => {
  await repository(async (root) => {
    const broker = parkingBroker(t, root);
    let fd = null;
    try {
      const log = join(root, "darwin-witness.log");
      fd = openSync(log, "wx", 0o600);
      const logPath = realpathSync.native(log);
      assert.equal((await broker.next())[0], "listening");
      const connected = broker.next();
      const descendantCode = `${broker.parked}\nsocket.once('connect', () => { process.send('ready'); process.disconnect(); });`;
      const leaderCode = [
        `const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(descendantCode)}], { detached: false, stdio: ['ignore', 1, 2, 'ipc'] });`,
        "let ready = false;",
        "child.once('message', (msg) => { if (msg === 'ready') { ready = true; process.exit(0); } });",
        "child.once('error', () => process.exit(2));",
        "child.once('exit', () => { if (!ready) process.exit(3); });",
      ].join(" ");
      const leader = spawn(process.execPath, ["-e", leaderCode], {
        cwd: root,
        env,
        detached: true,
        stdio: ["ignore", fd, fd],
      });
      const pgid = leader.pid;
      const exited = once(leader, "exit", { signal: t.signal });
      const leaderFailed = exited.then(([code, signal]) => {
        if (code !== 0 || signal !== null) {
          throw new Error(`Darwin witness leader failed (code=${code}, signal=${signal})`);
        }
        return new Promise(() => {});
      });
      leaderFailed.catch(() => {});
      const [brokerEvent] = await Promise.race([connected, leaderFailed]);
      const [exitCode, exitSignal] = await exited;
      assert.equal(exitCode, 0);
      assert.equal(exitSignal, null);
      assert.equal(brokerEvent, "connected");
      const handle = startDarwinProcessGroupWitness(pgid, { logPath });
      try {
        assert.deepEqual(await handle.promise, { status: "live" });
      } finally {
        handle.release();
      }
      const disconnected = broker.next();
      assert.notEqual(broker.release(), false, "parked descendant is released through broker");
      assert.equal((await disconnected)[0], "closed");
      await waitForPosixGroupExit(pgid, {
        logPath,
        timeoutMs: Number.POSITIVE_INFINITY,
        stopTimeoutMs: Number.POSITIVE_INFINITY,
      });
    } finally {
      await broker.close();
      if (fd !== null) {
        try { closeSync(fd); } catch { /* ignore */ }
      }
    }
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX private-channel EOF cleans the helper's owned group", async (t) => {
  await repository(async (root) => {
    const broker = parkingBroker(t, root);
    let helper, completion, failure;
    const wait = async (pending, signal = t.signal) => {
      signal.throwIfAborted();
      let abort;
      try {
        return await Promise.race([pending, new Promise((_, reject) => {
          abort = () => reject(signal.reason);
          signal.addEventListener("abort", abort, { once: true });
        })]);
      } finally { if (abort) signal.removeEventListener("abort", abort); }
    };
    try {
      assert.equal((await broker.next())[0], "listening");
      const receipt = join(root, ".git", "eof-receipt.json");
      const spec = Buffer.from(JSON.stringify({ command: process.execPath, args: ["-e", broker.parked], cwd: root, receipt })).toString("base64");
      const connected = broker.next();
      helper = spawn(process.execPath, [fileURLToPath(new URL("../launcher-process-group.mjs", import.meta.url)), spec],
        { cwd: root, env, detached: true, stdio: ["ignore", "ignore", "ignore", "ipc"] });
      // Local IPC disconnect need not produce ChildProcess's stdio-close
      // event. Exit observes the owned helper's actual termination/reaping.
      completion = once(helper, "exit");
      const exitedEarly = completion.then(([code, signal]) => {
        throw new Error(`POSIX helper exited before expected handshake (code=${code}, signal=${signal})`);
      });
      exitedEarly.catch(() => {});
      const ready = await wait(Promise.race([once(helper, "message"), exitedEarly]));
      assert.deepEqual(ready[0], { ready: true });
      helper.send({ kind: "start" });
      const firstBrokerEvent = await wait(Promise.race([connected, exitedEarly]));
      assert.equal(firstBrokerEvent[0], "connected");
      helper.disconnect();
      const [exitCode, exitSignal] = await wait(completion);
      assert.equal(existsSync(receipt), true, "POSIX helper wrote its cleanup receipt");
      const parsedReceipt = json(receipt);
      assert.equal(parsedReceipt.stopped, true);
      if (parsedReceipt.terminationError === "EPERM") {
        assert.equal(exitCode, 1, `POSIX helper EPERM refusal exited with code ${exitCode}`);
        assert.equal(exitSignal, null, `POSIX helper EPERM refusal terminated by signal ${exitSignal}`);
      } else {
        assert.equal(parsedReceipt.terminationError, undefined);
        assert.equal(exitCode, null, `POSIX helper exited with code ${exitCode} instead of group SIGKILL`);
        assert.equal(exitSignal, "SIGKILL", `POSIX helper terminated by signal ${exitSignal}`);
      }
      if (process.platform === "linux") {
        let procStatReadable = false;
        try {
          procStatReadable = /^\d+$/u.test(readFileSync("/proc/self/stat", "utf8").split(")").at(-1)?.trim().split(/\s+/u)[19] ?? "");
        } catch {
          procStatReadable = false;
        }
        if (procStatReadable) {
          assert.match(parsedReceipt.startTimeTicks ?? "", /^\d+$/u, "Linux helper receipt records startTimeTicks");
        } else {
          assert.equal(parsedReceipt.startTimeTicks, undefined, "Linux helper omits startTimeTicks when /proc/self/stat is unavailable");
        }
      }
      await waitForPosixGroupExit(helper.pid, {
        timeoutMs: Number.POSITIVE_INFINITY,
        stopTimeoutMs: Number.POSITIVE_INFINITY,
        ...(parsedReceipt.startTimeTicks ? { helperStartTimeTicks: BigInt(parsedReceipt.startTimeTicks) } : {}),
      });
      assert.equal(broker.release() === false, false);
    } catch (error) {
      failure = error;
    } finally {
      let cleanupError;
      try {
        if (helper?.connected) helper.disconnect();
        await broker.close(); // release the parked fixture even if an assertion failed
        if (completion) {
          if (failure && helper?.exitCode === null && helper?.signalCode === null) {
            try { process.kill(-helper.pid, "SIGKILL"); } catch { /* already gone */ }
            try { helper.kill("SIGKILL"); } catch { /* already gone */ }
          }
          // Reap the owned helper; on failure preserve the original error
          // instead of polling indefinitely for group absence.
          await completion;
        }
      } catch (error) {
        cleanupError = error;
      }
      if (failure && cleanupError) throw new AggregateError([failure, cleanupError], failure.message);
      if (failure) throw failure;
      if (cleanupError) throw cleanupError;
    }
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX absent helper receipt never becomes confirmed cleanup", async () => {
  await repository(async (root) => {
    copyLauncher(root);
    const helper = join(root, "scripts", "launcher-process-group.mjs");
    writeFileSync(helper, readFileSync(helper, "utf8").replaceAll("writeFileSync(spec.receipt,", "writeFileSync(spec.receipt + '.missing',"));
    const module = await import(pathToFileURL(join(root, "scripts", "launcher-stop.mjs")).href);
    const runDir = await createRun({ root, detached: true, stages: [stage("unused")] }, env);
    const control = stopController(runDir, json(join(runDir, "request.json")));
    let probes = 0;
    try {
      await assert.rejects(module.runPosixCommand(process.execPath, ["-e", ""], { cwd: root, env,
        log: join(runDir, "missing.log"), runDir, control, groupExitTimeoutMs: Number.POSITIVE_INFINITY,
        groupProbe() { probes += 1; throw Object.assign(new Error("probe must not run before receipt validation"), { code: "ESRCH" }); } }),
      (error) => error.cleanupUnconfirmed === true);
      assert.equal(probes, 0, "missing helper receipt must reject before probing the process group");
    } finally { control.close(); }
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX stop retained before admission starts no command", async () => {
  await repository(async (root) => {
    const runDir = await createRun({ root, full: true, detached: true, notifyTo: "fixture-parent", stages: [stage("never", "throw Error('must not run')")] }, env);
    await requestStop(basename(runDir), { root, actor: "before-owner", reason: "superseded before admission" });
    const result = await executeRun(runDir, env);
    assert.deepEqual([result.state, result.reason, result.interrupted], ["failed", "stopped", true]);
    assert.equal(result.stop.actor, "before-owner");
    assert.ok(result.stages.every(({ state }) => state === "unrun"));
    assert.equal(result.processCleanup, undefined);
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX normal exit isolates IPC and does not wait for an escaped fixture", async (t) => {
  await repository(async (root) => {
    // This broker and the detached witness are deliberately outside the
    // helper's group. Fixture cleanup owns them, never the stop adapter.
    const broker = parkingBroker(t, root);
    const runDir = await createRun({ root, detached: true, stages: [stage("unused")] }, env);
    const control = stopController(runDir, json(join(runDir, "request.json")));
    const log = join(runDir, "escaped.log");
    let pending;
    try {
      assert.equal((await broker.next())[0], "listening");
      const connected = broker.next();
      const escaped = `${broker.parked}
        socket.once('connect', () => { require('node:fs').writeSync(4, 'ready'); require('node:fs').closeSync(4); });`;
      // Deliberate fd inheritance exercises the Linux risk. Darwin can
      // expose a Node-owned fd 3 that posix_spawn refuses with EBADF.
      const inherited = process.platform === "linux" ? 3 : "ignore";
      const source = `const fs = require('node:fs');
        if (fs.fstatSync(3).isSocket()) throw Error('workload inherited private IPC');
        console.log('private IPC isolated');
        const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(escaped)}],
          { detached: true, stdio: ['ignore','ignore','ignore',${JSON.stringify(inherited)},'pipe'] });
        let ready = false;
        child.once('error', error => { console.error('escaped fixture spawn failed:', error.code); process.exit(1); });
        child.once('exit', code => { if (!ready) { console.error('escaped fixture ended before ready:', code); process.exit(1); } });
        child.stdio[4].once('data', () => { ready = true; process.exit(0); });`;
      pending = runPosixCommand(process.execPath, ["-e", source], { cwd: root, env,
        log, runDir, control, groupExitTimeoutMs: Number.POSITIVE_INFINITY });
      assert.equal((await Promise.race([connected, pending.then((result) => ["ended", result.code])]))[0], "connected");
      const result = await pending;
      assert.equal(result.code, 0);
      assert.equal(result.cleanup.confirmed, true);
      assert.match(readFileSync(join(runDir, "escaped.log"), "utf8"), /private IPC isolated/u);
      const disconnected = broker.next();
      assert.notEqual(broker.release(), false, "outside fixture still lives after helper cleanup");
      assert.equal((await disconnected)[0], "closed");
    } catch (error) {
      if (existsSync(log)) {
        const diagnostic = `\nEscaped fixture output before cleanup:\n${readFileSync(log, "utf8").slice(-4096)}`;
        error.message += diagnostic;
        if (typeof error.stack === "string") error.stack += diagnostic;
      }
      throw error;
    } finally { await broker.close(); if (pending) await pending.catch(() => {}); control.close(); }
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX unsolicited helper stop cannot pass a TERM-clean workload", async (t) => {
  await repository(async (root) => {
    const broker = parkingBroker(t, root);
    let pending;
    try {
      assert.equal((await broker.next())[0], "listening");
      const source = `process.on('SIGTERM', () => process.exit(0)); ${broker.parked}
        socket.once('connect', () => process.kill(process.ppid, 'SIGTERM'));`;
      const runDir = await createRun({ root, detached: true, notifyTo: "fixture-parent", stages: [stage("interrupted", source), stage("later")] }, env);
      pending = executeRun(runDir, env, () => {}, {
        posixGroupExitTimeoutMs: Number.POSITIVE_INFINITY,
        posixHelperCloseTimeoutMs: Number.POSITIVE_INFINITY,
      });
      const result = await pending;
      assert.deepEqual([result.state, result.exitCode], ["failed", 1]);
      assert.equal(result.interrupted, undefined, "no operator stop intent was supplied");
      assert.equal(result.stop, undefined);
      assert.equal(result.stages[1].state, "unrun");
      assert.match(result.stages[0].error, /without a controller request/u);
      const proof = json(result.processCleanup[0].receipt);
      assert.deepEqual([proof.stopped, proof.code], [true, 0], "a clean root exit cannot disguise helper cancellation");
      assert.equal(result.processCleanup[0].confirmed, true);
    } finally { await broker.close(); if (pending) await pending; }
  });
});

if (["darwin", "linux"].includes(process.platform)) test("POSIX stop after helper startup prevents workload admission", async () => {
  await repository(async (root) => {
    const local = copyLauncher(root);
    const path = join(root, "scripts", "launcher-stop.mjs");
    const original = readFileSync(path, "utf8");
    const changed = original.replace('child.once("message", (message) => {', `child.once("message", async (message) => {
      await requestStop(basename(runDir), { root: cwd, actor: 'startup-owner', reason: 'stop before start' });
      try { control.check(); } catch (error) { if (error.reason !== 'stopped') throw error; }`);
    assert.notEqual(changed, original);
    writeFileSync(path, changed);
    const module = await import(pathToFileURL(local).href);
    const marker = join(root, ".git", "workload-ran");
    const runDir = await module.createRun({ root, detached: true, notifyTo: "fixture-parent",
      stages: [stage("never", `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'ran')`)] }, env);
    const result = await module.executeRun(runDir, env, () => {}, {
      posixGroupExitTimeoutMs: Number.POSITIVE_INFINITY,
      posixHelperCloseTimeoutMs: Number.POSITIVE_INFINITY,
    });
    assert.deepEqual([result.state, result.reason, result.interrupted, result.stop.actor], ["failed", "stopped", true, "startup-owner"]);
    assert.equal(existsSync(marker), false);
    assert.equal(result.processCleanup[0].confirmed, true);
    const proof = json(result.processCleanup[0].receipt);
    assert.deepEqual([proof.stopped, proof.code, proof.signal], [true, null, null], "helper stopped before spawning a workload");
  });
});


}


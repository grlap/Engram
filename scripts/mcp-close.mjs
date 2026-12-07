import assert from "node:assert/strict";
import { cpus } from "node:os";

// Report a slow close while waiting for the actual child and stdio outcome.
export const CLOSE_NOTICE_MS = 60_000;
const MAX_NODE_TIMEOUT_MS = 0x7fff_ffff;
const SHUTDOWN_STAGES = new Set([
  "input_ended", "transport_close_started", "transport_close_finished",
  "trace_flush_started", "trace_flush_finished", "service_waiting_returned",
  "store_owner_drop_started", "store_owner_drop_finished",
]);

/** Interval CPU counters, sampled before EOF as well as while closing.
 * These measure host activity, not the cause of a particular process delay.
 * No child process, store content or blocking shell sampler is involved.
 */
export class HostLoadSamples {
  constructor({ now = () => performance.now(), read = cpus, automatic = true } = {}) {
    this.now = now;
    this.read = read;
    this.samples = [];
    this.sample();
    if (automatic) {
      this.timer = setInterval(() => this.sample(), 1000);
      this.timer.unref();
    }
  }

  sample() {
    try {
      const processors = this.read();
      const total = processors.reduce((sum, cpu) => sum + Object.values(cpu.times).reduce((a, b) => a + b, 0), 0);
      const idle = processors.reduce((sum, cpu) => sum + cpu.times.idle, 0);
      this.samples.push({ at: this.now(), total, idle, processors: processors.length });
      if (this.samples.length > 32) this.samples.shift();
    } catch {
      this.unavailable = true;
    }
  }

  report(eofAt) {
    const intervals = [];
    for (let index = 1; index < this.samples.length; index++) {
      const before = this.samples[index - 1];
      const after = this.samples[index];
      const total = after.total - before.total;
      const idle = after.idle - before.idle;
      if (total <= 0 || idle < 0 || idle > total || after.processors !== before.processors) continue;
      intervals.push({
        from_eof_ms: before.at - eofAt,
        to_eof_ms: after.at - eofAt,
        host_cpu_busy_fraction: (total - idle) / total,
        processors: after.processors,
      });
    }
    return {
      state: intervals.length ? "measured" : "unknown",
      before_eof: intervals.some(interval => interval.to_eof_ms <= 0),
      intervals,
      sample_failed: this.unavailable ?? false,
      attribution: "host CPU intervals; correlation does not establish shutdown causation",
    };
  }

  stop() { clearInterval(this.timer); }
}

/** Times are monotonic event-callback observations, not kernel exit times. */
export class McpCloseObservation {
  constructor({ now = () => performance.now() } = {}) {
    this.now = now;
    this.milestones = [];
    this.outcome = new Promise((resolve, reject) => {
      this.resolveOutcome = resolve;
      this.rejectOutcome = reject;
    });
    // Avoid unhandled rejection if a failure arrives before check() awaits.
    this.outcome.catch(() => {});
  }

  exited(code, signal) {
    this.exit ??= { code, signal, at: this.now() };
    if (signal !== null || code !== 0) this.resolveOutcome(this.exit);
  }

  didClose(code, signal) {
    this.close ??= { code, signal, at: this.now() };
    this.resolveOutcome(this.close);
  }

  didFail(error) {
    this.rejectOutcome(error);
  }

  /** Retain fixed stage names/times only; never copy arbitrary stderr fields. */
  shutdownMilestone(record) {
    if (record.engram_mcp_shutdown_trace !== 1 || !SHUTDOWN_STAGES.has(record.stage)
        || !Number.isFinite(record.server_elapsed_ms) || record.server_elapsed_ms < 0) return false;
    this.milestones.push({ stage: record.stage, server_elapsed_ms: record.server_elapsed_ms, received_at: this.now() });
    if (this.milestones.length > 32) this.milestones.shift();
    return true;
  }

  shutdownReport(started) {
    return {
      state: this.milestones.length ? "observed" : "unknown",
      milestones: this.milestones.map(({ received_at, ...record }) => ({ ...record, received_from_eof_ms: received_at - started })),
      missing: [...SHUTDOWN_STAGES].filter(stage => !this.milestones.some(record => record.stage === stage)),
      limitation: "best-effort trace; missing stages and uninstrumented cleanup remain unknown",
    };
  }

  async check({ started, child, pending = 0, stderr = "", collect = () => ({ state: "unknown" }), warn = console.error, signal, abortExitTimeoutMs = CLOSE_NOTICE_MS } = {}) {
    if (typeof abortExitTimeoutMs !== "number" || Number.isNaN(abortExitTimeoutMs) || abortExitTimeoutMs < 0
        || (Number.isFinite(abortExitTimeoutMs) && abortExitTimeoutMs > MAX_NODE_TIMEOUT_MS)) {
      throw new RangeError(`MCP abort exit timeout must be between 0 and ${MAX_NODE_TIMEOUT_MS} or Infinity`);
    }
    const readStderr = () => {
      try { return typeof stderr === "function" ? stderr() : stderr; }
      catch (error) { return `<stderr unavailable: ${error?.message ?? error}>`; }
    };
    const readPending = () => {
      try { return typeof pending === "function" ? pending() : pending; }
      catch { return null; }
    };
    const snapshot = (extra = {}) => ({
      elapsed_ms: this.now() - started,
      pid: child?.pid,
      pending: readPending(),
      exit: this.exit ?? null,
      shutdown_trace: this.shutdownReport(started),
      host_load: collect(),
      ...extra,
    });
    const terminateChild = () => {
      let killReturned;
      let terminationError = null;
      try {
        if (typeof child?.kill === "function") killReturned = child.kill("SIGKILL");
      } catch (error) {
        terminationError = String(error?.message ?? error);
      }
      for (const stream of [child?.stdin, child?.stdout, child?.stderr]) {
        try { stream?.destroy?.(); } catch { /* best-effort stream cleanup */ }
      }
      return { killReturned, terminationError };
    };
    const armChildExitWait = () => {
      if (typeof child?.once !== "function" || child.exitCode != null || child.signalCode != null
          || this.exit || this.close) {
        return { wait: Promise.resolve(), cancel() {} };
      }
      let finish;
      let onError;
      const wait = new Promise((resolve) => {
        finish = () => {
          child.off?.("exit", finish);
          child.off?.("close", finish);
          child.off?.("error", onError);
          resolve();
        };
        onError = () => {
          if (child.pid === undefined || child.exitCode != null || child.signalCode != null) {
            finish();
          }
        };
        child.once("exit", finish);
        child.once("close", finish);
        child.on?.("error", onError);
      });
      return {
        wait,
        cancel() {
          child.off?.("exit", finish);
          child.off?.("close", finish);
          child.off?.("error", onError);
        },
      };
    };
    const awaitExitBounded = async (exitWait) => {
      if (!Number.isFinite(abortExitTimeoutMs)) {
        await exitWait.wait;
        return false;
      }
      let exitTimer;
      let timedOut = false;
      try {
        await Promise.race([
          exitWait.wait,
          new Promise((resolve) => {
            exitTimer = setTimeout(() => {
              timedOut = true;
              exitWait.cancel();
              resolve();
            }, Math.max(0, abortExitTimeoutMs));
            exitTimer.unref?.();
          }),
        ]);
      } finally {
        clearTimeout(exitTimer);
      }
      return timedOut;
    };
    const abortError = async () => {
      const pendingAtAbort = readPending();
      const alreadyClosed = Boolean(this.close);
      const alreadyExited = alreadyClosed || Boolean(
        this.exit || child?.exitCode != null || child?.signalCode != null,
      );
      const exitWait = armChildExitWait();
      let killReturned;
      let terminationError = null;
      let exitUnconfirmed = false;
      if (alreadyExited) {
        for (const stream of [child?.stdin, child?.stdout, child?.stderr]) {
          try { stream?.destroy?.(); } catch { /* best-effort stream cleanup */ }
        }
        exitWait.cancel();
      } else {
        ({ killReturned, terminationError } = terminateChild());
        if (terminationError === null && killReturned !== false) {
          exitUnconfirmed = await awaitExitBounded(exitWait);
        } else {
          exitWait.cancel();
        }
        if (exitUnconfirmed || terminationError !== null || killReturned === false) {
          // Release event-loop ref on an unconfirmed live child so the test
          // runner cannot hang indefinitely; process-exit custody remains active.
          try { child?.unref?.(); } catch { /* best-effort handle release */ }
        }
      }
      const extra = {
        pending: pendingAtAbort,
        ...(terminationError !== null ? { termination_error: terminationError } : {}),
        ...(killReturned === false ? { kill_returned: false } : {}),
        ...(exitUnconfirmed ? { exit_unconfirmed: true } : {}),
      };
      let details;
      try { details = JSON.stringify(snapshot(extra)); }
      catch { details = JSON.stringify({ pid: child?.pid ?? null, exit: this.exit ?? null, ...extra }); }
      const phase = alreadyClosed
        ? "after close"
        : (alreadyExited ? "before stdio close" : "before exit");
      return new Error(`MCP server close aborted ${phase}: ${details}: ${readStderr()}`);
    };
    if (signal?.aborted) throw await abortError();
    const timer = setTimeout(() => {
      try {
        warn(`MCP server still closing: ${JSON.stringify(snapshot())}`);
      } catch {
        try { warn(`MCP server still closing: pid=${child?.pid}`); } catch { /* non-failing notice */ }
      }
    }, CLOSE_NOTICE_MS);
    timer.unref?.();
    let onAbort;
    let abortPending = null;
    const detachAbort = () => {
      if (signal && onAbort) {
        signal.removeEventListener("abort", onAbort);
        onAbort = undefined;
      }
    };
    try {
      const outcomePromise = signal
        ? Promise.race([
          this.outcome,
          new Promise((_, reject) => {
            onAbort = () => {
              abortPending = Promise.resolve().then(abortError);
              abortPending.then(reject, reject);
            };
            signal.addEventListener("abort", onAbort, { once: true });
          }),
        ])
        : this.outcome;
      const { code, signal: exitSignal } = await outcomePromise;
      detachAbort();
      if (abortPending) throw await abortPending;
      if (exitSignal !== null || code !== 0) {
        // Best-effort stderr drain: give already-queued stderr pipe chunks one
        // turn to flow through the existing listener before destroying streams
        // that a descendant might still hold open.
        await new Promise(resolve => setImmediate(resolve));
        // A descendant can keep inherited pipes open after the server exits.
        for (const stream of [child?.stdin, child?.stdout, child?.stderr]) {
          try { stream?.destroy?.(); } catch { /* best-effort stream cleanup */ }
        }
      }
      assert.equal(exitSignal, null, `MCP server terminated by ${exitSignal}`);
      assert.equal(code, 0, `MCP server exited code=${code}: ${readStderr()}`);
    } finally {
      clearTimeout(timer);
      detachAbort();
    }
  }
}

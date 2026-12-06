import assert from "node:assert/strict";
import { cpus } from "node:os";

// Report a slow close while waiting for the actual child and stdio outcome.
export const CLOSE_NOTICE_MS = 60_000;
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
    this.outcome = new Promise(resolve => { this.resolveOutcome = resolve; });
  }

  exited(code, signal) {
    this.exit ??= { code, signal, at: this.now() };
    if (signal !== null || code !== 0) this.resolveOutcome(this.exit);
  }

  didClose(code, signal) {
    this.close ??= { code, signal, at: this.now() };
    this.resolveOutcome(this.close);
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

  async check({ started, child, pending = 0, stderr = "", collect = () => ({ state: "unknown" }), warn = console.error }) {
    const timer = setTimeout(() => {
      try {
        warn(`MCP server still closing: ${JSON.stringify({
          elapsed_ms: this.now() - started,
          pid: child.pid,
          pending: typeof pending === "function" ? pending() : pending,
          exit: this.exit ?? null,
          shutdown_trace: this.shutdownReport(started),
          host_load: collect(),
        })}`);
      } catch {
        try { warn(`MCP server still closing: pid=${child.pid}`); } catch { /* non-failing notice */ }
      }
    }, CLOSE_NOTICE_MS);
    try {
      const { code, signal } = await this.outcome;
      if (signal !== null || code !== 0) {
        // Best-effort stderr drain: give already-queued stderr pipe chunks one
        // turn to flow through the existing listener before destroying streams
        // that a descendant might still hold open.
        await new Promise(resolve => setImmediate(resolve));
        // A descendant can keep inherited pipes open after the server exits.
        for (const stream of [child.stdin, child.stdout, child.stderr]) stream?.destroy?.();
      }
      assert.equal(signal, null, `MCP server terminated by ${signal}`);
      const message = typeof stderr === "function" ? stderr() : stderr;
      assert.equal(code, 0, `MCP server exited code=${code}: ${message}`);
    } finally {
      clearTimeout(timer);
    }
  }
}

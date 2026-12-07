import { resolve } from "node:path";
import { spawn } from "node:child_process";
import { CLOSE_NOTICE_MS, HostLoadSamples, McpCloseObservation } from "../mcp-close.mjs";

const liveChildren = new Set();
let processExitListenerAttached = false;

function terminateLiveChildrenOnExit() {
  for (const child of liveChildren) {
    try { child?.kill?.("SIGKILL"); } catch { /* process is exiting */ }
  }
  liveChildren.clear();
}

function registerLiveChild(child) {
  if (!child) return () => {};
  if (!processExitListenerAttached) {
    processExitListenerAttached = true;
    process.once("exit", terminateLiveChildrenOnExit);
  }
  liveChildren.add(child);
  return () => { liveChildren.delete(child); };
}

function failPending(pending, error) {
  for (const { reject } of pending.values()) reject(error);
  pending.clear();
}

function parseJsonRpcFrame(line, context = "") {
  let message;
  try {
    message = JSON.parse(line);
  } catch (error) {
    return { error: new Error(`Malformed JSON-RPC stdout frame${context}: ${line} (${error.message})`) };
  }
  if (!message || typeof message !== "object" || Array.isArray(message) || message.jsonrpc !== "2.0") {
    return { error: new Error(`Invalid JSON-RPC stdout frame${context}: ${line}`) };
  }
  const hasId = Object.hasOwn(message, "id");
  const hasResult = Object.hasOwn(message, "result");
  const hasError = Object.hasOwn(message, "error");
  const hasMethod = Object.hasOwn(message, "method");
  if (hasMethod && typeof message.method === "string" && message.method !== "" && !hasId && !hasResult && !hasError) {
    if (Object.hasOwn(message, "params") && (message.params === null || typeof message.params !== "object")) {
      return { error: new Error(`Invalid JSON-RPC notification params${context}: ${line}`) };
    }
    return { kind: "notification", message };
  }
  if (hasMethod) {
    return { error: new Error(`Unexpected JSON-RPC request frame${context}: ${line}`) };
  }
  const validId = typeof message.id === "string" || (typeof message.id === "number" && Number.isFinite(message.id));
  if (!hasId || !validId) {
    return { error: new Error(`JSON-RPC response missing valid id${context}: ${line}`) };
  }
  if (hasResult === hasError) {
    return { error: new Error(`JSON-RPC response for id=${JSON.stringify(message.id)} must carry exactly one of result or error${context}: ${line}`) };
  }
  if (hasError && (!message.error || typeof message.error !== "object" || Array.isArray(message.error))) {
    return { error: new Error(`JSON-RPC error response for id=${JSON.stringify(message.id)} must carry an error object${context}: ${line}`) };
  }
  return { kind: "response", message, hasError };
}

// Bind the one client class to the entry point's shared support closures.
export function createMcpClient({ root, binary, SOFT_TIMING_MS, PHASE_TRACE_ENV, MAX_PHASE_RECORDS, timingLine, recordWalSample, phaseNotice, phaseTraceLine, assertProseNamesFields, spawnImpl = spawn, getTestSignal = () => undefined }) {
class McpClient {
  #closing = false;
  #releaseExitCustody = () => {};
  #releaseAbortCustody = () => {};

  constructor(engramHome, sessionId, actorContext, actorId = sessionId, extraArgs = [], { phaseTrace = true, softTimingMs = SOFT_TIMING_MS, cwd = root, signal = getTestSignal() } = {}) {
    this.engramHome = engramHome;
    this.signal = signal;
    this.nextId = 1;
    this.pending = new Map();
    this.stderr = "";
    this.buffer = "";
    this.stderrBuffer = "";
    this.phaseTrace = phaseTrace;
    this.phaseRecords = new Map();
    this.phaseLines = 0;
    this.callStages = new Map();
    this.stageLines = 0;
    this.traceInstance = undefined;
    // Slow calls whose record had not arrived when they settled.
    this.awaitingPhase = new Set();
    // The calls at or above this many milliseconds get a phase line.
    this.softTimingMs = softTimingMs;
    this.phaseNotices = [];
    const args = [
      "--home",
      engramHome,
      "mcp",
      "--actor-id",
      actorId,
      "--session-id",
      sessionId,
      "--source-skill",
      "engram-dogfood",
      ...extraArgs,
    ];
    this.args = [...args];
    const environment = { ...process.env };
    if (actorContext === undefined) delete environment.ENGRAM_ACTOR_CONTEXT;
    else environment.ENGRAM_ACTOR_CONTEXT = actorContext;
    if (phaseTrace) environment[PHASE_TRACE_ENV] = "1";
    else delete environment[PHASE_TRACE_ENV];
    this.child = spawnImpl(binary, args, {
      cwd,
      env: environment,
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.closeObservation = new McpCloseObservation();
    this.hostLoad = new HostLoadSamples();
    this.transportFailure = null;
    this.protocolFailure = null;
    this.heldStdout = null;
    this.heldBuffer = "";
    this.rawStdoutWaiters = [];
    this.stdoutClosed = false;
    this.child.stderr.setEncoding("utf8").on("data", (chunk) => this.receiveStderr(chunk));
    this.child.stdout.setEncoding("utf8").on("data", (chunk) => {
      if (this.heldStdout !== null) {
        this.heldStdout.push(chunk);
        this.heldBuffer += chunk.toString("utf8");
        this.#resolveHeldWaiters();
        return;
      }
      this.#receive(chunk);
    });
    this.child.stdout.on("error", (error) => this.failTransport(error));
    this.child.stdout.on("close", () => {
      this.stdoutClosed = true;
      this.#resolveHeldWaiters();
      if (this.rawStdoutWaiters.length > 0) {
        const error = new Error(`MCP stdout closed before expected held reply arrived: ${this.stderr}${this.stderrBuffer}`);
        for (const { reject } of this.rawStdoutWaiters.splice(0)) reject(error);
      }
      if (this.heldStdout !== null && this.heldStdout.length > 0) return;
      if (this.buffer.trim() !== "") {
        this.failProtocol(new Error(`Truncated JSON-RPC stdout frame: ${this.buffer.trim()}`));
      }
      this.failTransport(new Error(`MCP stdout closed before answering pending requests: ${this.stderr}${this.stderrBuffer}`));
    });
    this.closed = new Promise((resolvePromise) => {
      this.child.once("close", (code, signal) => {
        this.#releaseExitCustody();
        this.#releaseAbortCustody();
        this.closeObservation.didClose(code, signal);
        this.hostLoad.stop();
        this.flushStderr();
        this.#resolveHeldWaiters();
        if (this.rawStdoutWaiters.length > 0) {
          const error = new Error(`MCP server closed code=${code} signal=${signal} before expected held reply arrived: ${this.stderr}`);
          for (const { reject } of this.rawStdoutWaiters.splice(0)) reject(error);
        }
        if (this.heldStdout === null || this.heldStdout.length === 0 || signal !== null || code !== 0) {
          this.failTransport(new Error(`MCP server closed code=${code} signal=${signal}: ${this.stderr}`));
        }
        resolvePromise({ code, signal });
      });
    });
    let abortExitTimer = null;
    const clearAbortExitTimer = () => {
      if (abortExitTimer !== null) {
        clearTimeout(abortExitTimer);
        abortExitTimer = null;
      }
    };
    const terminateOnAbort = () => {
      if (this.#closing) return;
      const alreadyExited = Boolean(
        this.closeObservation.exit || this.closeObservation.close
          || this.child?.exitCode != null || this.child?.signalCode != null,
      );
      if (!alreadyExited) {
        let killReturned;
        let killFailed = false;
        try {
          if (typeof this.child?.kill === "function") killReturned = this.child.kill("SIGKILL");
        } catch {
          killFailed = true;
        }
        if (killFailed || killReturned === false) {
          try { this.child?.unref?.(); } catch { /* best-effort handle release */ }
        } else if (abortExitTimer === null) {
          abortExitTimer = setTimeout(() => {
            abortExitTimer = null;
            try { this.child?.unref?.(); } catch { /* best-effort handle release */ }
          }, CLOSE_NOTICE_MS);
          abortExitTimer.unref?.();
        }
      }
      for (const stream of [this.child?.stdin, this.child?.stdout, this.child?.stderr]) {
        try { stream?.destroy?.(); } catch { /* best-effort stream cleanup */ }
      }
      this.failTransport(new Error(`MCP test aborted before close: ${this.stderr}${this.stderrBuffer}`));
    };
    const unregisterLiveChild = registerLiveChild(this.child);
    let exitCustodyReleased = false;
    this.#releaseExitCustody = () => {
      clearAbortExitTimer();
      if (exitCustodyReleased) return;
      exitCustodyReleased = true;
      unregisterLiveChild();
    };
    let abortCustodyReleased = false;
    this.#releaseAbortCustody = () => {
      if (abortCustodyReleased) return;
      abortCustodyReleased = true;
      this.signal?.removeEventListener("abort", terminateOnAbort);
    };
    if (this.signal) {
      if (this.signal.aborted) terminateOnAbort();
      else this.signal.addEventListener("abort", terminateOnAbort, { once: true });
    }
    this.child.on("exit", (code, signal) => {
      this.#releaseExitCustody();
      this.serverExited(code, signal);
    });
    this.child.on("error", (error) => {
      if (this.child.pid === undefined || this.child.exitCode != null || this.child.signalCode != null) {
        this.#releaseExitCustody();
        this.#releaseAbortCustody();
      }
      this.failTransport(error);
    });
    this.child.stdin.on("error", (error) => this.failTransport(error));
  }

  // The phase line beside a slow call's soft-threshold line. The record
  // follows the response on another pipe: when it is not here yet, the call
  // reads as unavailable now and its record is printed when it arrives,
  // never waited for. Called through the prototype by the notice test.
  slowCallNotice(id) {
    if (!this.phaseTrace) {
      phaseNotice(this, phaseTraceLine(id, undefined, "trace off"));
    } else if (this.phaseRecords.has(id)) {
      phaseNotice(this, phaseTraceLine(id, this.phaseRecords.get(id)));
    } else {
      phaseNotice(this, phaseTraceLine(id, undefined, "record not yet received"));
      this.awaitingPhase.add(id);
    }
  }

  failTransport(error) {
    this.transportFailure ??= error;
    for (const { reject } of this.rawStdoutWaiters.splice(0)) reject(this.transportFailure);
    failPending(this.pending, this.transportFailure);
  }

  failProtocol(error) {
    this.protocolFailure ??= error;
    this.failTransport(error);
  }

  // Buffer raw stdout chunks without delivering them to pending JSON-RPC
  // callers, simulating a client that has not consumed the server's reply yet.
  holdReplies() {
    this.heldStdout ??= [];
    this.heldBuffer ??= "";
  }

  #inspectHeldResponses(expectedId) {
    if (this.heldStdout === null || this.heldStdout.length === 0) return { matched: false };
    if (expectedId === undefined) return { matched: true };
    const lines = this.heldBuffer.split("\n");
    lines.pop(); // Ignore any trailing incomplete line without a newline terminator.
    for (const raw of lines) {
      const trimmed = raw.trim();
      if (trimmed === "") continue;
      const parsed = parseJsonRpcFrame(trimmed, " while holding replies");
      if (parsed.error) return { matched: false, error: parsed.error };
      if (parsed.kind === "notification") continue;
      if (parsed.message.id !== expectedId) {
        return { matched: false, error: new Error(`Unexpected JSON-RPC response id while holding replies (wanted ${JSON.stringify(expectedId)}): ${trimmed}`) };
      }
      return { matched: true };
    }
    return { matched: false };
  }

  #resolveHeldWaiters() {
    if (this.rawStdoutWaiters.length === 0) return;
    const remaining = [];
    for (const waiter of this.rawStdoutWaiters) {
      const inspected = this.#inspectHeldResponses(waiter.expectedId);
      if (inspected.error) waiter.reject(inspected.error);
      else if (inspected.matched) waiter.resolve();
      else remaining.push(waiter);
    }
    this.rawStdoutWaiters = remaining;
  }

  // Resolves once a complete newline-delimited response matching expectedId
  // (or any raw chunk when expectedId is omitted) has been buffered while
  // replies are held, or rejects if a complete frame is malformed or the
  // server exits or closes stdout first.
  nextRawStdout(expectedId) {
    const inspected = this.#inspectHeldResponses(expectedId);
    if (inspected.error) return Promise.reject(inspected.error);
    if (inspected.matched) return Promise.resolve();
    if (this.transportFailure) return Promise.reject(this.transportFailure);
    if (this.stdoutClosed || this.child.exitCode !== null || this.child.signalCode !== null) {
      return Promise.reject(new Error(`MCP stdout or server already closed before expected held reply id=${expectedId} arrived: ${this.stderr}${this.stderrBuffer}`));
    }
    return new Promise((resolve, reject) => {
      this.rawStdoutWaiters.push({ expectedId, resolve, reject });
    });
  }

  releaseReplies() {
    if (this.heldStdout === null) return;
    const chunks = this.heldStdout;
    this.heldStdout = null;
    this.heldBuffer = "";
    for (const chunk of chunks) this.#receive(chunk);
    if (this.stdoutClosed) {
      if (this.buffer.trim() !== "") {
        this.failProtocol(new Error(`Truncated JSON-RPC stdout frame: ${this.buffer.trim()}`));
      }
      if (this.pending.size > 0) {
        this.failTransport(new Error(`MCP stdout closed before answering pending requests: ${this.stderr}${this.stderrBuffer}`));
      }
    }
  }

  // Stderr may still be draining at exit, so a partial line stays buffered
  // until close; the message only shows it. Called through the prototype by
  // the stderr test, as the methods below are.
  serverExited(code, signal) {
    this.closeObservation?.exited(code, signal);
    if (signal !== null || code !== 0) {
      const error = new Error(
        `MCP server exited code=${code} signal=${signal}: ${this.stderr}${this.stderrBuffer}`,
      );
      this.failTransport(error);
    }
  }

  // A last stderr fragment with no newline, such as a partial message at
  // exit, still reaches the diagnostics once stderr has closed.
  flushStderr() {
    if (this.stderrBuffer === "") return;
    this.stderr += this.stderrBuffer;
    this.stderrBuffer = "";
  }

  // Phase records are kept apart from other stderr, so error messages stay
  // readable, and every one is written to the test log; a record split
  // across chunks is reassembled by line.
  receiveStderr(chunk) {
    this.stderrBuffer += chunk.toString("utf8");
    for (;;) {
      const newline = this.stderrBuffer.indexOf("\n");
      if (newline < 0) return;
      const line = this.stderrBuffer.slice(0, newline + 1);
      this.stderrBuffer = this.stderrBuffer.slice(newline + 1);
      let record;
      if (line.startsWith('{"') && (line.includes('"engram_mcp_call_stage"') || line.includes('"engram_mcp_trace_instance"'))) {
        try { record = JSON.parse(line); } catch { record = undefined; }
        if (record?.engram_mcp_trace_instance === 1) {
          this.traceInstance = record.trace_instance;
          console.error(`MCP trace instance: ${line.trimEnd()}`);
          continue;
        }
        if (record?.engram_mcp_call_stage === 1) {
          this.stageLines = (this.stageLines ?? 0) + 1;
          console.error(`MCP call stage: ${line.trimEnd()}`);
          // Only the explicit safe association is indexed. Raw unassociated
          // rows remain in the log, never joined by a guessed wire ID.
          if (record.correlation === "numeric" && Number.isSafeInteger(record.call_seq)) {
            this.callStages ??= new Map();
            const key = `${record.trace_instance}:${record.call_seq}`;
            const rows = this.callStages.get(key) ?? [];
            if (rows.length < 8) rows.push(record);
            this.callStages.set(key, rows);
            if (this.callStages.size > MAX_PHASE_RECORDS) this.callStages.delete(this.callStages.keys().next().value);
          }
          continue;
        }
        record = undefined;
      }
      if (line.startsWith('{"') && line.includes('"engram_mcp_shutdown_trace"')) {
        try { record = JSON.parse(line); } catch { record = undefined; }
        if (record && this.closeObservation?.shutdownMilestone(record)) {
          console.error(`MCP shutdown record: ${line.trimEnd()}`);
          continue;
        }
        record = undefined;
      }
      if (line.startsWith('{"') && line.includes('"engram_mcp_phase_trace"')) {
        try { record = JSON.parse(line); } catch { record = undefined; }
      }
      if (record === undefined) {
        this.stderr += line;
        continue;
      }
      this.phaseLines++;
      console.error(`MCP phase record: ${line.trimEnd()}`);
      if (record.id === null) continue;
      this.phaseRecords.set(record.id, record);
      if (this.phaseRecords.size > MAX_PHASE_RECORDS) {
        this.phaseRecords.delete(this.phaseRecords.keys().next().value);
      }
      if (this.awaitingPhase.delete(record.id)) phaseNotice(this, phaseTraceLine(record.id, record));
    }
  }

  #receive(chunk) {
    this.buffer += chunk.toString("utf8");
    for (;;) {
      const newline = this.buffer.indexOf("\n");
      if (newline < 0) return;
      const line = this.buffer.slice(0, newline).trim();
      this.buffer = this.buffer.slice(newline + 1);
      if (line === "") continue;
      const parsed = parseJsonRpcFrame(line);
      if (parsed.error) {
        this.failProtocol(parsed.error);
        return;
      }
      if (parsed.kind === "notification") continue;
      const { message, hasError } = parsed;
      const pending = this.pending.get(message.id);
      if (!pending) {
        this.failProtocol(new Error(`Unexpected JSON-RPC response id=${JSON.stringify(message.id)}: ${line}`));
        return;
      }
      this.pending.delete(message.id);
      if (hasError) pending.reject(new Error(JSON.stringify(message.error)));
      else pending.resolve(message.result);
    }
  }

  request(method, params) {
    const id = this.nextId++;
    const message = { jsonrpc: "2.0", id, method };
    if (params !== undefined) message.params = params;
    return new Promise((resolvePromise, reject) => {
      if (this.transportFailure) {
        reject(this.transportFailure);
        return;
      }
      if (this.child.exitCode != null || this.child.signalCode != null) {
        reject(new Error(`MCP server exited before ${method}: ${this.stderr}${this.stderrBuffer}`));
        return;
      }
      this.pending.set(id, { resolve: resolvePromise, reject });
      try {
        this.child.stdin.write(`${JSON.stringify(message)}\n`, (error) => {
          if (error) this.failTransport(error);
        });
      } catch (error) {
        this.failTransport(error);
      }
    });
  }

  notify(method, params) {
    const message = { jsonrpc: "2.0", method };
    if (params !== undefined) message.params = params;
    this.child.stdin.write(`${JSON.stringify(message)}\n`);
  }

  async initialize() {
    const initialized = await this.request("initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "engram-dogfood", version: "1" },
    });
    this.instructions = initialized.instructions;
    this.notify("notifications/initialized");
    return initialized;
  }

  async toolNames() {
    return new Set((await this.tools()).map(({ name }) => name));
  }

  async tools() {
    const listed = await this.request("tools/list", {});
    return listed.tools;
  }

  async call(name, arguments_ = {}) {
    const started = performance.now();
    const id = this.nextId;
    let result;
    let elapsed;
    try {
      result = await this.request("tools/call", { name, arguments: arguments_ });
    } finally {
      elapsed = performance.now() - started;
      if (elapsed >= this.softTimingMs) {
        const timing = timingLine("call", name, elapsed, recordWalSample(this.engramHome));
        if (timing !== undefined) console.error(timing);
        this.slowCallNotice(id);
      }
    }
    assertProseNamesFields(name, result);
    return result;
  }

  async close({ signal } = {}) {
    // Closing the last SQLite owner may checkpoint/remove the WAL. Capture
    // it before EOF as well as on slow calls and before fixture cleanup.
    recordWalSample(this.engramHome);
    this.hostLoad?.sample();
    // Plain stand-ins in the phase-rendering tests have only a close promise.
    const observation = this.closeObservation ?? new McpCloseObservation();
    if (!this.closeObservation) {
      this.closed.then(
        ({ code, signal: exitSignal }) => observation.didClose(code, exitSignal),
        (error) => observation.didFail(error),
      );
    }
    const started = observation.now();
    if (!this.child.stdin.destroyed) this.child.stdin.end();
    const isRealClient = #closing in this;
    const effectiveSignal = signal && this.signal && signal !== this.signal
      ? AbortSignal.any([this.signal, signal])
      : (signal ?? this.signal);
    if (isRealClient) this.#closing = true;
    try {
      await observation.check({
        started,
        child: this.child,
        pending: () => this.pending.size,
        stderr: () => `${this.stderr}${this.stderrBuffer ?? ""}`,
        collect: () => this.hostLoad?.report(started) ?? { state: "unknown" },
        signal: effectiveSignal,
      });
    } catch (error) {
      if (isRealClient && effectiveSignal?.aborted) {
        this.failTransport(error);
      }
      throw error;
    } finally {
      if (isRealClient) {
        this.#closing = false;
      }
      this.hostLoad?.stop();
      // Slow calls whose record never came read as unavailable, on a failed
      // close as much as on a clean one.
      for (const id of this.awaitingPhase) {
        phaseNotice(this, phaseTraceLine(id, this.phaseRecords.get(id), "no record before close"));
      }
      this.awaitingPhase.clear();
    }
    if (this.protocolFailure) throw this.protocolFailure;
  }

}

  return McpClient;
}

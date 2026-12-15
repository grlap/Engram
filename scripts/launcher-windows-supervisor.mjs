import { basename, join } from "node:path";

const recordToken = /^[a-z0-9-]+$/u;
const win32CreatedPattern = /^win32:(\d+)$/u;
const powerShellNamePattern = /^powershell(?:\.exe)?$/iu;
const quote = (value) => JSON.stringify(value).replace(/[\u0085\u2028\u2029]/gu,
  (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);

function failedProbe(query) {
  if (query?.error) return query.error.message;
  if (query?.signal) return `stopped by ${query.signal}`;
  const detail = query?.stderr?.trim();
  return `exit ${query?.status}${detail ? `: ${detail.slice(0, 200)}` : ""}`;
}

function fileTimeInterval(created, coarse = false) {
  if (typeof created !== "string") return null;
  const match = win32CreatedPattern.exec(created);
  if (!match) return null;
  const min = BigInt(match[1]);
  return { min, max: coarse ? min + 9n : min };
}

function sanitizeProcessName(name) {
  if (typeof name !== "string") return null;
  const trimmed = name.trim();
  return trimmed ? trimmed.slice(0, 256) : null;
}

// One-shot, unfiltered Windows WMI query for every direct child of `parentPid`.
// It never filters by process name or command line, because the fixed
// PowerShell job bootstrap receives run/spec details via environment variables
// rather than command-line arguments.
export function directChildrenOfPid(parentPid, {
  platform = process.platform,
  probes,
  wmiFileTime,
  warnWhileBlocking = (_label, action) => action(),
  env = process.env,
  root,
  cacheKey,
} = {}) {
  return warnWhileBlocking("direct child process query", () => {
    const unknown = (why) => ({ state: "unknown", why });
    if (!Number.isSafeInteger(parentPid) || parentPid <= 0) return unknown("malformed parent process id");
    if (platform !== "win32") return unknown(`direct child query requires win32, not ${platform}`);
    if (typeof probes?.powershell !== "function") return unknown("Windows PowerShell probe is unavailable");
    if (typeof wmiFileTime !== "function") return unknown("WMI time parser is unavailable");
    const script = `$ErrorActionPreference = 'Stop'
$PSModuleAutoloadingPreference = 'None'
function Escape-Json([object]$v) {
  if ($null -eq $v) { return 'null' }
  $s = [string]$v
  $sb = [System.Text.StringBuilder]::new('"')
  for ($i = 0; $i -lt $s.Length; $i++) {
    $c = $s[$i]
    $code = [int][char]$c
    if ($c -eq '"') { [void]$sb.Append('\\"') }
    elseif ($c -eq '\\') { [void]$sb.Append('\\\\') }
    elseif ($code -lt 32) { [void]$sb.Append('\\u' + $code.ToString('x4')) }
    else { [void]$sb.Append($c) }
  }
  [void]$sb.Append('"')
  return $sb.ToString()
}
try {
  $items = [System.Collections.Generic.List[string]]::new()
  $searcher = [System.Management.ManagementObjectSearcher]::new('SELECT ProcessId, ParentProcessId, Name, CreationDate FROM Win32_Process WHERE ParentProcessId = ${parentPid}')
  try {
    $collection = $searcher.Get()
    try {
      foreach ($p in $collection) {
        try {
          [void]$items.Add(('{"pid":' + [uint32]$p['ProcessId'] + ',"parentPid":' + [uint32]$p['ParentProcessId'] + ',"name":' + (Escape-Json $p['Name']) + ',"creationDate":' + (Escape-Json $p['CreationDate']) + '}'))
        } finally { $p.Dispose() }
      }
    } finally { $collection.Dispose() }
  } finally { $searcher.Dispose() }
  '{"ok":true,"children":[' + [string]::Join(',', $items.ToArray()) + ']}'
} catch {
  '{"ok":false,"error":' + (Escape-Json $_.Exception.GetType().Name) + '}'
}`;
    const query = probes.powershell(script, env, { ...(root !== undefined ? { root } : {}), ...(cacheKey !== undefined ? { key: cacheKey } : {}) });
    if (query.error || query.signal || query.status !== 0) return unknown(`direct child query failed: ${failedProbe(query)}`);
    let parsed;
    try { parsed = JSON.parse((query.stdout ?? "").trim()); }
    catch { return unknown("unreadable direct child query"); }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return unknown("unreadable direct child query");
    if (parsed.ok !== true) {
      return unknown(typeof parsed.error === "string" && parsed.error.trim() ? parsed.error.trim().slice(0, 128) : "direct child query failed");
    }
    if (!Array.isArray(parsed.children)) return unknown("unreadable direct child query");
    const children = [];
    for (const row of parsed.children) {
      if (!row || typeof row !== "object" || Array.isArray(row)) return unknown("malformed direct child row");
      if (!Number.isSafeInteger(row.pid) || row.pid <= 0 || row.parentPid !== parentPid) {
        return unknown("malformed direct child row");
      }
      const ticks = typeof row.creationDate === "string" ? wmiFileTime(row.creationDate) : null;
      children.push({
        pid: row.pid,
        parentPid: row.parentPid,
        name: sanitizeProcessName(row.name),
        created: ticks !== null ? `win32:${ticks}` : null,
        coarse: ticks !== null,
      });
    }
    return { state: "ok", children };
  });
}

function selectAffectedStage(result) {
  const stages = Array.isArray(result.stages) ? result.stages : [];
  const byName = (name) => typeof name === "string" ? stages.find((entry) => entry && typeof entry === "object" && entry.name === name) : undefined;
  const selected = byName(result.recovered?.stage)
    ?? (result.runCleanup?.command?.kind === "stage" ? byName(result.runCleanup.command.name) : undefined)
    ?? stages.find((entry) => entry && typeof entry === "object"
      && (entry.state === "running" || entry.outcome === "unknown" || entry.cleanup?.confirmed === false))
    ?? null;
  if (!selected) return null;
  const name = typeof selected.name === "string" && recordToken.test(selected.name) ? selected.name : "unknown-stage";
  const state = ["running", "failed", "passed", "unrun"].includes(selected.state) ? selected.state : "unknown";
  const outcome = selected.outcome === "unknown" || state === "running" || !Number.isSafeInteger(selected.code)
    ? "unknown" : "settled";
  return { name, state, outcome };
}

function cleanupReceiptStatus(result, stopProtocol) {
  if (result.reason === "process-cleanup-unconfirmed") return "unconfirmed";
  if (result.runCleanup?.confirmed === false) return "unconfirmed";
  const entries = [
    ...(Array.isArray(result.stages) ? result.stages : []),
    ...(Array.isArray(result.preflight) ? result.preflight : []),
  ];
  if (entries.some((entry) => entry && typeof entry === "object" && entry.cleanup?.confirmed === false)) {
    return "unconfirmed";
  }
  if (result.reason === "stopped") {
    return result.runCleanup?.confirmed === true && result.runCleanup?.activeProcesses === 0 ? "confirmed" : "missing";
  }
  const interruptedOrUnknown = result.interrupted === true
    || !["passed", "failed"].includes(result.state)
    || !result.ended
    || entries.some((entry) => entry && typeof entry === "object"
      && (entry.state === "running" || entry.outcome === "unknown"));
  if (interruptedOrUnknown) return "missing";
  const recorded = Array.isArray(result.processCleanup) ? result.processCleanup : [];
  const executedStages = (Array.isArray(result.stages) ? result.stages : [])
    .filter((entry) => entry && typeof entry === "object" && entry.state !== "unrun").length;
  if (recorded.length > 0 && recorded.length >= executedStages
    && recorded.every((entry) => entry && typeof entry === "object"
      && entry.method === stopProtocol && entry.confirmed === true && entry.activeProcesses === 0)) {
    return "confirmed";
  }
  return "missing";
}

function preservedRunFacts(runDir, request, result, { completionMetadata, stopProtocol, now }) {
  if (!result || typeof result !== "object") {
    return {
      verdict: "UNKNOWN",
      affectedStage: null,
      cleanupReceipt: "unknown",
      sourceIdAfter: "unknown",
    };
  }
  const metadata = completionMetadata(request ?? {}, result, now);
  return {
    verdict: metadata.verdict,
    affectedStage: selectAffectedStage(result),
    cleanupReceipt: cleanupReceiptStatus(result, stopProtocol),
    sourceIdAfter: result.sourceIdAfter && typeof result.sourceIdAfter === "object" ? "present" : "unknown",
  };
}

// One-shot, strictly read-only inspection of whether the original executor or a
// direct Windows job supervisor (`powershell.exe` or any other direct child of
// the executor PID) could still be running after an interrupted detached
// Windows FULL with a missing cleanup receipt.
//
// Ordering is load-bearing for a negative result:
//   1. Validate saved run artifacts and host scope without mutating anything.
//   2. Confirm on the recorded Windows host that the original executor cannot
//      still spawn a supervisor (gone, or PID reused by a strictly later
//      process using existing creation-time semantics including coarse WMI
//      precision).
//   3. Only after step 2 succeeds, query all direct children of the original
//      executor PID without filtering by process name or command line.
export async function inspectWindowsSupervisor(runDir, {
  readJson,
  recordedExecutor,
  completionMetadata,
  host,
  sameHost,
  wellFormedHost,
  wellFormedCreated,
  sameCreation,
  identify,
  listDirectChildren,
  stopProtocol = "windows-job-v1",
  now = Date.now(),
} = {}) {
  const runId = basename(runDir);
  const resultsPath = join(runDir, "results.json");
  const requestPath = join(runDir, "request.json");
  const completionRequestPath = join(runDir, "completion.request.json");

  const makeReport = ({
    decision,
    reason,
    queryOrder,
    executor = null,
    directChildren = { queried: false, available: false, count: null, candidates: [] },
    preserved,
  }) => ({
    runId,
    resultsPath,
    requestPath,
    decision,
    hold: decision !== "absent-owner",
    reason,
    scope: "original-executor-and-direct-children-only",
    queryOrder,
    executor,
    directChildren,
    preserved,
    gateCredit: "none",
    activeIndexSufficient: false,
    originalEvidenceUnmodified: true,
    schedulerAction: decision === "absent-owner" ? "check-resource-overlap-before-scheduling" : "retain-hold",
  });

  let result;
  try { result = readJson(resultsPath); }
  catch {
    return makeReport({
      decision: "hold",
      reason: "results-unreadable",
      queryOrder: "not-queried",
      preserved: preservedRunFacts(runDir, null, null, { completionMetadata, stopProtocol, now }),
    });
  }
  if (!result || typeof result !== "object" || Array.isArray(result)
    || result.runId !== runId || !Array.isArray(result.stages)) {
    return makeReport({
      decision: "hold",
      reason: "results-mismatch",
      queryOrder: "not-queried",
      preserved: preservedRunFacts(runDir, null, null, { completionMetadata, stopProtocol, now }),
    });
  }

  let request;
  try { request = readJson(requestPath); }
  catch {
    return makeReport({
      decision: "hold",
      reason: "request-unreadable",
      queryOrder: "not-queried",
      preserved: preservedRunFacts(runDir, {}, result, { completionMetadata, stopProtocol, now }),
    });
  }
  if (!request || typeof request !== "object" || Array.isArray(request) || request.runId !== runId) {
    return makeReport({
      decision: "hold",
      reason: "request-mismatch",
      queryOrder: "not-queried",
      preserved: preservedRunFacts(runDir, {}, result, { completionMetadata, stopProtocol, now }),
    });
  }

  let metadataRequest = request;
  try {
    const snapshot = readJson(completionRequestPath);
    if (!snapshot || typeof snapshot !== "object" || Array.isArray(snapshot) || snapshot.runId !== runId) {
      return makeReport({
        decision: "hold",
        reason: "request-mismatch",
        queryOrder: "not-queried",
        preserved: preservedRunFacts(runDir, request, result, { completionMetadata, stopProtocol, now }),
      });
    }
    metadataRequest = snapshot;
  } catch (error) {
    if (error?.code !== "ENOENT") {
      return makeReport({
        decision: "hold",
        reason: "request-unreadable",
        queryOrder: "not-queried",
        preserved: preservedRunFacts(runDir, request, result, { completionMetadata, stopProtocol, now }),
      });
    }
  }

  const preserved = preservedRunFacts(runDir, metadataRequest, result, { completionMetadata, stopProtocol, now });

  if (request.stopProtocol !== stopProtocol || request.full !== true || request.detached !== true) {
    return makeReport({
      decision: "hold",
      reason: "unsupported-run-protocol",
      queryOrder: "not-queried",
      preserved,
    });
  }

  const executor = recordedExecutor(result);
  if (executor === null) {
    return makeReport({
      decision: "hold",
      reason: "executor-unpublished",
      queryOrder: "not-queried",
      preserved,
    });
  }
  if (executor.unidentifiable || !executor.host || !wellFormedHost(executor.host)) {
    return makeReport({
      decision: "hold",
      reason: "executor-unidentifiable",
      queryOrder: "not-queried",
      preserved,
    });
  }
  if (!wellFormedHost(host) || host.platform !== "win32" || !sameHost(executor.host, host)) {
    return makeReport({
      decision: "hold",
      reason: "executor-elsewhere",
      queryOrder: "not-queried",
      executor: { pid: executor.pid, created: executor.created, status: "not-queried" },
      preserved,
    });
  }
  if (executor.created !== null && !win32CreatedPattern.test(executor.created)) {
    return makeReport({
      decision: "hold",
      reason: "executor-elsewhere",
      queryOrder: "not-queried",
      executor: { pid: executor.pid, created: executor.created, status: "not-queried" },
      preserved,
    });
  }

  // Step 2: Establish the original executor cannot still spawn a supervisor
  // strictly before enumerating direct children of its PID.
  let found;
  try { found = await identify(executor.pid); }
  catch { found = { state: "unknown", why: "executor identity probe threw" }; }

  if (!found || typeof found !== "object" || found.state === "unknown") {
    return makeReport({
      decision: "hold",
      reason: "executor-unknown",
      queryOrder: "executor-only-stopped-before-children",
      executor: { pid: executor.pid, created: executor.created, status: "unknown" },
      preserved,
    });
  }

  let executorStatus;
  let reusedInterval = null;
  let reusedCreated = null;
  const recordedInterval = executor.created !== null ? fileTimeInterval(executor.created, false) : null;

  if (found.state === "gone") {
    executorStatus = "gone";
  } else if (found.state === "alive") {
    if (executor.created === null) {
      return makeReport({
        decision: "hold",
        reason: "executor-unidentifiable",
        queryOrder: "executor-only-stopped-before-children",
        executor: { pid: executor.pid, created: null, status: "unidentifiable" },
        preserved,
      });
    }
    if (sameCreation(executor.created, found)) {
      return makeReport({
        decision: "hold",
        reason: "executor-alive",
        queryOrder: "executor-only-stopped-before-children",
        executor: { pid: executor.pid, created: executor.created, status: "alive" },
        preserved,
      });
    }
    if (!wellFormedCreated(found.created) || !win32CreatedPattern.test(found.created)) {
      return makeReport({
        decision: "hold",
        reason: "executor-unidentifiable",
        queryOrder: "executor-only-stopped-before-children",
        executor: { pid: executor.pid, created: executor.created, status: "unidentifiable" },
        preserved,
      });
    }
    const foundInterval = fileTimeInterval(found.created, found.coarse === true);
    if (!foundInterval || !recordedInterval || foundInterval.min <= recordedInterval.max) {
      return makeReport({
        decision: "hold",
        reason: "executor-clock-anomalous",
        queryOrder: "executor-only-stopped-before-children",
        executor: { pid: executor.pid, created: executor.created, status: "clock-anomalous", currentCreated: found.created },
        preserved,
      });
    }
    executorStatus = "pid-reused";
    reusedInterval = foundInterval;
    reusedCreated = found.created;
  } else {
    return makeReport({
      decision: "hold",
      reason: "executor-unknown",
      queryOrder: "executor-only-stopped-before-children",
      executor: { pid: executor.pid, created: executor.created, status: "unknown" },
      preserved,
    });
  }

  const executorReport = {
    pid: executor.pid,
    created: executor.created,
    status: executorStatus,
    ...(reusedCreated ? { currentCreated: reusedCreated } : {}),
  };

  // Step 3: Only now account for all direct children of the original executor PID.
  let childrenQuery;
  try { childrenQuery = await listDirectChildren(executor.pid); }
  catch { childrenQuery = { state: "unknown", why: "direct child probe threw" }; }

  if (!childrenQuery || typeof childrenQuery !== "object" || childrenQuery.state !== "ok"
    || !Array.isArray(childrenQuery.children)) {
    return makeReport({
      decision: "hold",
      reason: "child-query-failed",
      queryOrder: "executor-first-then-unfiltered-direct-children",
      executor: executorReport,
      directChildren: { queried: true, available: false, count: null, candidates: [] },
      preserved,
    });
  }
  if (childrenQuery.partial === true || childrenQuery.truncated === true) {
    return makeReport({
      decision: "hold",
      reason: "child-query-partial",
      queryOrder: "executor-first-then-unfiltered-direct-children",
      executor: executorReport,
      directChildren: { queried: true, available: false, count: null, candidates: [] },
      preserved,
    });
  }

  const candidates = [];
  for (const row of childrenQuery.children) {
    if (!row || typeof row !== "object" || Array.isArray(row)
      || !Number.isSafeInteger(row.pid) || row.pid <= 0 || row.parentPid !== executor.pid) {
      return makeReport({
        decision: "hold",
        reason: "child-query-malformed",
        queryOrder: "executor-first-then-unfiltered-direct-children",
        executor: executorReport,
        directChildren: { queried: true, available: false, count: null, candidates: [] },
        preserved,
      });
    }
    const name = sanitizeProcessName(row.name);
    const created = typeof row.created === "string" && win32CreatedPattern.test(row.created) ? row.created : null;
    const coarse = created !== null && row.coarse === true;
    const childInterval = created !== null ? fileTimeInterval(created, coarse) : null;
    let association;
    if (executorStatus === "gone") {
      if (!childInterval) association = "unverified-creation";
      else if (recordedInterval && childInterval.max < recordedInterval.min) association = "ambiguous-clock";
      else association = "possible-original-child";
    } else {
      if (!childInterval) association = "ambiguous-pid-reuse";
      else if (recordedInterval && childInterval.max < recordedInterval.min) association = "ambiguous-clock";
      else if (reusedInterval && childInterval.min <= reusedInterval.max) association = "possible-older-executor-child";
      else association = "ambiguous-pid-reuse";
    }
    candidates.push({
      pid: row.pid,
      parentPid: row.parentPid,
      name,
      created,
      coarse,
      isPowerShell: name !== null && powerShellNamePattern.test(name),
      association,
    });
  }

  if (candidates.length === 0) {
    return makeReport({
      decision: "absent-owner",
      reason: executorStatus === "gone" ? "executor-gone-no-children" : "executor-pid-reused-no-children",
      queryOrder: "executor-first-then-unfiltered-direct-children",
      executor: executorReport,
      directChildren: { queried: true, available: true, count: 0, candidates: [] },
      preserved,
    });
  }

  let reason;
  if (candidates.some((entry) => entry.isPowerShell
    && ["possible-original-child", "possible-older-executor-child", "unverified-creation"].includes(entry.association))) {
    reason = "live-supervisor-candidate";
  } else if (executorStatus === "pid-reused") {
    reason = "pid-reuse-ambiguous-child";
  } else if (candidates.some((entry) => entry.association === "possible-original-child")) {
    reason = "live-child-candidate";
  } else {
    reason = "ambiguous-child-evidence";
  }

  return makeReport({
    decision: "hold",
    reason,
    queryOrder: "executor-first-then-unfiltered-direct-children",
    executor: executorReport,
    directChildren: { queried: true, available: true, count: candidates.length, candidates },
    preserved,
  });
}

export function formatWindowsSupervisorInspection(report) {
  const headline = report.decision === "absent-owner" ? "ABSENT_OWNER" : "HOLD";
  const runId = typeof report.runId === "string" && recordToken.test(report.runId) ? report.runId : quote(String(report.runId));
  const lines = [
    `WINDOWS_SUPERVISOR ${headline} ${runId}`,
    `results: ${report.resultsPath}`,
    `request: ${report.requestPath}`,
    `decision: ${report.decision}`,
    `reason: ${report.reason}`,
    `hold: ${report.hold}`,
    `scope: ${report.scope}`,
    `query-order: ${report.queryOrder}`,
  ];
  if (report.executor) {
    const created = report.executor.created === null ? "null" : quote(report.executor.created);
    const current = report.executor.currentCreated ? ` currentCreated=${quote(report.executor.currentCreated)}` : "";
    lines.push(`executor: pid=${report.executor.pid} status=${report.executor.status} created=${created}${current}`);
  } else {
    lines.push("executor: unavailable");
  }
  if (!report.directChildren.queried) {
    lines.push("direct-children: not-queried");
  } else if (!report.directChildren.available) {
    lines.push("direct-children: unavailable");
  } else {
    lines.push(`direct-children: count=${report.directChildren.count} filter=none`);
    for (const candidate of report.directChildren.candidates) {
      const name = candidate.name === null ? "unknown" : quote(candidate.name);
      const created = candidate.created === null ? "unknown" : quote(candidate.created);
      lines.push(`candidate: pid=${candidate.pid} parentPid=${candidate.parentPid} name=${name} created=${created} association=${candidate.association}`);
    }
  }
  lines.push(`preserved-verdict: ${report.preserved.verdict}`);
  if (report.preserved.affectedStage) {
    const { name, state, outcome } = report.preserved.affectedStage;
    lines.push(`affected-stage: ${name} state=${state} outcome=${outcome}`);
  } else {
    lines.push("affected-stage: none");
  }
  lines.push(
    `cleanup-receipt: ${report.preserved.cleanupReceipt}`,
    `source-id-after: ${report.preserved.sourceIdAfter}`,
    `gate-credit: ${report.gateCredit}`,
    `active-index-sufficient: ${report.activeIndexSufficient}`,
    `original-evidence: ${report.originalEvidenceUnmodified ? "unmodified" : "modified"}`,
    `scheduler-action: ${report.schedulerAction}`,
  );
  return `${lines.join("\n")}\n`;
}

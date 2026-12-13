// Test fixtures send facts through the ordinary host evidence protocol.
// They assert a registered producer; they do not attest that a command ran.
import { createHash } from "node:crypto";

// A complete identity standing for a label, for flows that assert no real tree.
export function labelledSourceId(label) {
  return measuredSource({ source_revision: label }).source_id;
}

function measuredSource(source) {
  if (source.source_id) return source;
  const { source_revision: revision, git_tree: tree, ...scope } = source;
  const digest = createHash("sha256").update(revision).digest("hex").slice(0, 40);
  return { ...scope, source_id: {
    commit: revision.startsWith("git-commit:") ? revision.slice("git-commit:".length) : digest,
    tree: tree ?? (revision.startsWith("git-tree:") ? revision.slice("git-tree:".length) : digest),
    submodules: [], changes: [],
  } };
}

export async function observeSource({ request, policy, binding, key, source, changed = false }) {
  source = measuredSource(source);
  const root = await request({ operation: "named_root_read", run_id: binding.run_id, claim_id: binding.claim_id });
  const time = new Date().toISOString();
  const occurrence = changed ? {
    kind: "inter_turn_change",
    source_change: { detection: "assumed_missing_baseline", workspace_id: source.workspace_id,
      sighting: { source_basis: source, observed_at: time } },
  } : { kind: "source_sighting", source_basis: source, observed_at: time };
  const currentPolicy = policy();
  return request({
    operation: "execution_observe", idempotency_key: key, binding,
    root_basis: { capture_run_cut: root.read_cut.position, latest_event: root.latest_event?.event ?? null,
      state: root.named_root },
    observed_interval: { from: time, through: time }, occurrence,
    causality: { kind: "unknown" },
    policy_basis: { mode: "account_if_eligible", project_policy_epoch: currentPolicy.epoch,
      policy: currentPolicy.policy, obligation_rule_set: currentPolicy.obligation_rules },
  });
}

export async function ensureRoot({ request, binding, key, source }) {
  let root = await request({ operation: "named_root_read", run_id: binding.run_id, claim_id: binding.claim_id });
  if (root.named_root.state === "none") {
    await request({ operation: "named_root_bind", claim_id: binding.claim_id, claim_fence: binding.claim_fence,
      workspace_id: source.workspace_id, generation: 1, named_at: new Date().toISOString(),
      kind: "bound", idempotency_key: `${key}-root` });
    root = await request({ operation: "named_root_read", run_id: binding.run_id, claim_id: binding.claim_id });
  }
  return root;
}

// A new registration states its input as a complete source_id; the commit
// input is retired.
export async function recordCheck(options) {
  const record = await prepareRegisteredCheck(options);
  return options.request(record);
}

// On Windows, Node's wall clock can still show an earlier millisecond after
// Engram acknowledges a binding. The control read exposes the host's named_at,
// but registration is checked against the store's recorded_at for that event.
async function registrationTime(database, event) {
  const now = Date.now();
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(database, { readOnly: true });
  try {
    const row = db.prepare(`SELECT json_extract(CAST(canonical_json AS TEXT), '$.recorded_at') AS recorded_at
      FROM objects WHERE object_id = ? AND object_kind = 'named_root_binding'`).get(event);
    if (!row) throw new Error(`Missing fixture binding ${event}`);
    return new Date(Math.max(now, Date.parse(row.recorded_at))).toISOString();
  } finally {
    db.close();
  }
}

export async function prepareRegisteredCheck({ database, request, binding, session, key, source, checkFingerprint }) {
  const root = await ensureRoot({ request, binding, key, source });
  const time = await registrationTime(database, root.latest_event.event);
  const command = "fixture registered check";
  const hostRun = `test-${key}`;
  return {
    operation: "verification_record", operation_key: `termal-run:${hostRun}`,
    registration: { host_run_id: hostRun, request_identity: key, registered_at: time,
      initiating_session_id: session, owning_session_id: session, binding,
      root: { workspace_id: source.workspace_id, generation: root.named_root.generation, state: "named" } },
    input: { kind: "source_id", source_id: source.source_id },
    run: { mode: "focused", command, started_at: time, finished_at: time, outcome: "passed" },
    checks: [{ stage: "focused", check_kind: "test", command,
      check_fingerprint: checkFingerprint ?? createHash("sha256").update(command).digest("hex"),
      started_at: time, completed_at: time, outcome: "passed", summary: "fixture host check", refs: [] }],
    post_run: { source_id: source.source_id },
  };
}

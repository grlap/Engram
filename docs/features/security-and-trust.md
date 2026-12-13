# Security & Trust

> Normative reference: [spec §7](../spec.md#7-audit-security--compliance).
> Related briefs: [write policy & review](write-policy-and-review.md),
> [sqlite store](sqlite-store.md),
> [Execution Observability](execution-observability.md),
> [local work system](local-work-system.md), and
> [execution pipeline](execution-pipeline.md).

Engram is designed for a work deployment, so audit and security properties
are V1 requirements — but the trust model is deliberately honest about what
V1 does and does not assure.

## Local database trust boundary

Engram does not make local SQLite storage tamper-proof. Someone with
independent write access can change rows or replace the file. Ordinary reads
need not detect every such edit.

Engram remains responsible for its writes, races, interrupted operations,
migration and restore. Validate inputs to supported commands, imports and
sync. For example, recovery must handle an interrupted import. A consistency
check promised by `doctor` belongs in that diagnostic. SQL fixtures may
exercise either case. Documented guarantees, including store-open refusal,
projection rebuild and backup verification, still apply.

## Display labels are not a security boundary

Terse work projections use `you`, stable project-scoped `peer-…` session labels,
and `peer-actor-…` actor-only labels. These are deterministic display
pseudonyms, not anonymization. Low-entropy inputs are dictionary-guessable.
There is no secret, reverse lookup, or alias resolution. A label never selects
the peer it describes. Handoff refuses generated label shapes before any
write and asks for a real session id from the host or coordinator. This is
a usability guard against unusable offers, not an authentication rule. Other
identity arguments retain their literal asserted-string behavior.

Canonical audit records retain real actor and session values. Rich verbose
`next`/`ls` JSON, including MCP, retains raw identity and integrity metadata.
Bodies, host-asserted context and project-memory attribution may identify a
source. Optional display omission is not a global confidentiality boundary.
See [CLI/MCP output contracts](cli-and-mcp.md#using-engram-as-an-agent).

## Asserted identity, stated as such

In V1, actor and authority context arrive from the proprietary runtime: a
text instruction supplied through the tools and skills in use. Engram records
it — `actor_id`, `actor_kind` (human / agent / system), originating
run/session, source/tool/skill metadata when available — together with an
**assurance level** saying how the identity was established. This is
*asserted* instruction/authority context, **not cryptographic identity**, and
no document in this repository may claim otherwise. No SSO/LDAP in V1.

The work CLI and MCP binding may also carry optional `ENGRAM_ACTOR_CONTEXT`:
free text describing execution context,
for example `model=opus-4.1;reasoning=high`. It is retained in the existing
actor provenance and passes the same Redactor inspection as its containing
event, note, evidence, or project memory. It is attribution only and never
changes the `actor_id` principal used for assignment, `--mine`, handoff, or
authority checks. Agent projections render it parenthetically and omit it when
absent. Relative actor words hide principal identifiers, but the context is
whatever bounded text the host asserted and may itself identify its source.
Host mistakes do not refuse every word: each unsafe-control run becomes one
space, surrounding whitespace is trimmed, and the result is cut on a UTF-8
boundary to 256 bytes. Altered input receives an
`actor_context:normalized` provenance marker; an empty result is absent.
Context is excluded from agent-protocol attempts, gate-observation replay, and
project-memory replay identity: an identical retry through those surfaces
returns the originally attributed result. Core storage request fingerprints still
bind the complete asserted actor context supplied to that request.

Task-sync setup preparation and materialization use a separate attribution
contract: they retain actor context verbatim in their private immutable intent
and journal, and in the materialization receipt. Present context must be
nonblank, at most 4096 UTF-8 bytes, and contain no control characters; invalid
context refuses the setup operation before creating state. They never silently
normalize this assertion, and an exact retry retains the first attribution.
An exactly empty actor context is absent; whitespace-only context is refused.

When a project-bound session records a `note` or `gate` after work completes,
its current asserted identity remains the evidence actor. A
`work_evidence:post_completion` / `post_completion` link in the same provenance
chain marks the late-finding path; the completed seal's historical claim and
fence bind the run but do not authenticate the new actor or restore authority.

The shell work surface does not turn missing host attribution into false
assurance. When `ENGRAM_ACTOR_ID` is absent it derives an actor from the first
nonblank conventional OS-user environment variable, or uses a synthetic
process actor if none exists. This is still asserted context, not an
authenticated OS identity. When `ENGRAM_SESSION_ID` is absent it creates one
stable id for that process. Durable actor provenance distinguishes
`defaulted:os_user_environment`, `defaulted:process_actor`, and
`defaulted:process_session`; injected values remain verbatim. A process-local
session id does not itself provide cross-command continuity between separate
CLI processes. The `local-process-` prefix is reserved for generated
process-default work sessions; a `local-process-v1-*` id may be reused for
seven days, after which the caller must omit `--session-id` to receive a fresh
process default. The CLI prints the generated id and that exact reuse
instruction on every such invocation. A successful default-session mutation
with `--json` repeats that caller-owned process-local fencing handle as
`effective_session_id`; it is not an authenticated principal.

If compliance-grade attribution ever becomes a deployment promise, a trusted
write gateway or `Signer`-backed signatures must ship with that deployment —
the port alone is not attestation.

Engram never controls an agent's tools: the agent can edit files or run
commands without asking it. Host observations are the host's asserted record
of what it saw, not attestation, unless a trusted gateway attests them.
Engram provides no organizational-authority mediation. Neither the
work-session connection nor a work claim is a security boundary: a caller
that bypasses the host or can directly mutate the store is outside Engram's
V1 assurance.

## Immutable history is the audit log

Versions, approvals, retractions, evidence, and tombstones are append-only
objects under minted ids. There is no separate audit channel to fall out of
sync with the data.

Work-session writes use scoped intent fingerprints and exact replay
receipts. Connections and fenced work claims remain operational state;
observations and policy versions are immutable records. A new database receives
the built-in policy
atomically; partial, missing, different-build, or corrupt control storage and
unknown safety-relevant policy/event schemas fail closed for every
ordinary store-open surface. `engram doctor --recover-policy` is the one
separately constrained exception: it opens the existing database read-only,
verifies the active selector plus every reachable policy, authority, and rule
set, and names invalid bindings with restore/inspection guidance. It returns
only a report, never a usable store handle; it cannot run MCP, the host channel,
work operations, schema initialization, or repair, and never selects or rewrites
a policy. Execution Observability records execution; it does not authorize or
prevent model turns or tool use. External actions still require their own
human authorization.

Ordinary open also refuses missing or malformed rebuildable indexes, triggers,
FTS tables, or derived projection tables without DDL. Only the explicit
`engram doctor --repair-projections` operator path may recreate those declared
objects, reconstruct project-memory state and work projections, recreate
disposable project-memory advertisements empty, and repopulate FTS, after full
durable-definition and policy preflight; it never repairs canonical, authority,
ordering, or idempotency state.

The active immutable policy also selects a canonical obligation-rule-set id.
For a new `execution_observe` request, `AccountIfEligible` supplies the policy
epoch, policy id and rule-set id, which must match the active selection before
accounting is considered. `AuditOnly` records without accounting. The stored
observation and generated obligations retain their original policy basis;
an exact retry replays the committed receipt before consulting mutable policy.
A later operator policy change cannot retroactively weaken or strengthen an
old execution fact. Unknown rule-set schemas or missing/corrupt selected
objects fail store open; V1's rule-set administrator is host/operator-only and
records asserted, redactor-inspected attribution rather than authenticated
identity.

## Sensitivity labels

`public` / `internal` / `restricted` / `secret-ref`, enforced at retrieval:
scope and sensitivity authorization run before anything enters an
agent-facing local-work delta or an off-host projection. Dense
local-work delivery retains unauthorized positions as typed omission markers
rather than returning the protected canonical payload. The planned generic
JSONL and portable exporters, and the shipped work-graph snapshot, exclude
`restricted` records unless explicitly widened. A whole-store artifact is
the exception: the shipped `engram backup`, the `store` kind of the designed
[off-host backup](off-host-backup.md) and the file that
[`migration export`](full-store-migration.md) writes each hold every row,
with restricted bodies and agent-private scratch, so such an artifact may
be kept only where the operator would keep the store itself, and a backup
copy may go only to a destination the operator has authorized for the whole
store. The `secret-ref` label is writer-asserted; snapshot save
carries that labelled body without dereferencing it and still runs the
redactor. The shipped save side of the
[work-graph snapshot](work-graph-snapshot.md) applies
the same defaults wherever a label exists, records each exclusion as a typed
placeholder, and reports the active redactor's no-op status before writing —
and today only memory versions bear a label, so a snapshot's work items,
blockers, evidence summaries, and source snapshots leave the host in full.
The shipped load side always replaces restricted bodies with permanently
typed, inert placeholders, including plaintext carried by a widened file;
a later widened save cannot recover that text from the destination store.
Agent-private scratch will never be portable. A configured remote is a
disclosure boundary even when it is the same provider as the code repository;
repository read access is not automatically work-state access.

The planned portable mode additionally requires complete executable
shared-state closure.
If a restricted shared object is needed to rebuild readiness, policy,
acceptance, completion, or a behavior-affecting feed, export must be authorized
for that object or release fails `portable_projection_incomplete`. A
provenance-only reference into excluded content may use an `ExclusionStub`
under its own minted id; because a stub leaks the target's existence, kind,
and id, the remote must be authorized for that metadata. If it is not, the result is a
marked-truncated backup/export, not an activatable portable store.

## Redaction: the real control

A pluggable `Redactor` port (DLP / secret scanning) runs on **every write**
and fails closed where policy demands. Secrets and PII are stored as vault
references, never as remembered values.

The Redactor may transform a candidate before canonical bytes and identity are
minted. Projection of an existing stored object is pass-or-exclude,
never rewrite-under-the-old-id. A sanitized derivative must be a new
canonical object with explicit provenance; portable feed closure still uses
the original position plus an exclusion stub/placeholder where permitted.

Host-supplied environment components (toolchain, sandbox/image label,
workspace id, and capability-map revision) are asserted audit context rather
than attestation. Every textual component passes through the write-time
redactor and a 256-byte bound before canonicalization. The shipped development
redactor is deliberately a visible no-op, so hosts must never place credentials
or other secret values in these fields.

Project-memory reads and writes use the cooperative asserted project binding.
Before persistence, mutations validate a non-empty, consistent actor/session
binding. This is not authenticated identity and does not invent a separate
memory policy, grant token, revocation object, or validity timeout.

The agent work protocol applies a separate authorized presentation projection.
`work_next` verifies each canonical source object, then emits a typed compact
summary beside the original dense position and object id. The id names the
canonical source, not the summary. Restricted or out-of-focus memory is a typed
omission at the same position; no body or structured value is delivered.
Body-free memory indexes and bounded history tails direct an authorized caller
to id-addressed on-demand reads. The host-internal tentative delivery cursor
is never exposed, and no cursor is staged for a changes-free query.

**V1 status:** no redaction backend is selected. The shipped implementation
is a **visibly labeled no-op for development**—surfaced in `engram doctor`
output—and implies no compliance assurance whatsoever. Portable replication
must report that state before its first push and apply the configured
sensitivity allowlist even when redaction is a no-op. Prevention matters
disproportionately here because persistence past a boundary (a portable
history, published report, or future shared store) cannot be reliably recalled.

## Purge realism

V1 purge is a logical tombstone. Physical erasure from the local SQLite store
is technically feasible but breaks the append-only contract and spans every
backup, portable head, and export, so it remains an exceptional, documented runbook with
preview and audit — not a CLI verb. Anything already published in a report
may live on in the external target's history regardless. See
[spec §6.5](../spec.md#65-forgetting-vs-purging).

## No raw transcripts

Raw session logs are not persisted by default; any ephemeral retention is
explicit, bounded, and audited.

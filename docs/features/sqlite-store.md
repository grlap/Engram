# SQLite Store

> Normative reference: [spec §3](../spec.md#3-storage--sync). Related briefs:
> [typed memory model](typed-memory-model.md),
> [security & trust](security-and-trust.md).

V1's canonical store is a single local SQLite database holding immutable
objects — versions, events, edges, evidence — as append-only rows keyed by a
minted id, written transactionally.
Append-only is a contract enforced by the core: nothing updates or deletes
object rows except the exceptional purge runbook.

“Single local database” means one per stable project id on the host, not one
per checkout or session. All concurrent sessions and isolated worktrees for
that project resolve the same database. Deriving the store solely from the
current working directory is forbidden because it silently forks memory.
The tracked `.engram-project` file supplies that identity; the database lives
under `ENGRAM_HOME/projects/<project-id-hash>/engram.db`, outside the checkout.

```
engram.db
  objects      # rows keyed by minted id — write-once
  work_items / work_prerequisites / work_blockers # shipped work graph projections
  work_root_executions / work_runs / work_claims  # shipped execution projections
  work_root_members # element rows for current root collections
  work_handoff_offers / work_run_evidence / work_completion_seals
  work_feed_heads / work_feed_entries # shipped typed dense project/root/run feeds
  work_operation_results # local-work and work-session (host_*) idempotency receipts
  work_session_state # mutable ambient focus + processed project-feed cursor; never authority
  control_anchors # passive history: shared project + external-reference rendezvous
  control_changes # passive history: audit index of earlier builds' turn reports
  control_connections  # current host-process generation; fences predecessors
  control_operation_results # passive history: receipts earlier builds stored, replayed as stored
  control_policy_operation_results # store-scoped operator-policy receipts
  report_assemblies / report_assembly_claims # target post-completion authority
  projections  # exact-current heads/status plus rebuildable indexes, FTS5 and derived tables
  project_memory_advertisements # disposable memory advertisement bookkeeping
  meta         # current-build marker; refuses stores created by another build
```

Root execution persistence uses canonical `work_root_delta` origins and
incremental heads. A `WorkEvent` carries the root identity, generation and
head address, not a copy of every root collection. `work_root_executions`
stores fixed metadata and that address; `work_root_members` stores individual
typed facts. A mutation inserts/deletes only changed members and updates the
fixed header, computing the full-state checksum on write for the new canonical
delta head. Operational reads decode the local projection rows directly without
re-hashing members or re-checking canonical event heads. The checksum is not a
stored-object address. Live completion uses a narrower
waiver fact proof: one fully checked current state, exact ancestor additions,
and no later removal, including remove/re-add. It checks the canonical delta
chain but not its historical full-state checksums. Doctor and graph export
replay every generation once: they check the whole delta chain and compare the
full-state checksum of its last head, not of each earlier head, so a false
checksum on an earlier head passes while the last head agrees. They do not
repair runtime rows. See the
[root-state contract](local-work-system.md#root-execution-and-work-run).
These full-history checks are requested explicitly, not scheduled by ordinary
open or completion. Projection repair with `--verify-all` (and the library
default `repair_rebuildable_projections`) calls `verify_all`, including full
root history replay, before commit; default `engram doctor --repair-projections`
rebuilds declared projections and skips `verify_all` (`full_audit: "not_run"`).
Backup and restore check their copies. Installing
a binary alone does not schedule an audit.
CI fixture audits do not check the
active store.

A native completion seal carries the exact pre-completion root head instead
of copied root accounting lists. Its canonical completion event must bind the
direct successor delta, not merely another head of the same generation.
Historical accounting is resolved from that sealed address. Missing current
holder/checkpoint accounting refuses completion; `done` does not repair it.

Tests measure canonical event/delta bytes and bound SQL payload bytes for
root projection writes. These measurements exclude SQLite record/page/index
encoding, WAL frames and disk I/O; they are not a disk-traffic guarantee.
The reopen test checks that payload size does not depend on unchanged history,
except for named, bounded metadata. It compares the same changed-member payload
at two history depths, both within a generation and when starting a new one.
Before measurement, the test names the allowed decimal-width fields: event and
work revision, delta sequence and previous/current revision, and the written
projection header revision. It subtracts their actual encoded widths and then
requires exact equality, not a tolerance equal to their maximum widths. Thus
even one unexplained byte fails; small regressions are not hidden by metadata
slack. These checks do not promise constant size for a larger actual change.
The ordinary Rust gate also writes a counterfactual full-copy payload and
requires it to exceed the same budgets as the positive tests. Both Rust gate
launchers run the long-history fixtures in a separate ignored-test scale
phase: 500 steps by default, or up to 1,000 with `ENGRAM_ROOT_DELTA_SCALE`.
Each step writes one or more root deltas. That phase also measures real completion and audit calls; flat replay
call counts do not imply bounded hashing work.
No old database bytes are rewritten or reclaimed by this format change.
Existing different-build stores still refuse ordinary open; cutover and any
live-store operation need a separate operator decision.

See [records from earlier builds](execution-observability.md#records-from-earlier-builds)
for the completed conversion and current import refusals. `control_anchors`,
`control_changes` and `control_operation_results` stay as passive history:
receipts earlier builds stored there stay where they were and still replay
for their exact key. New work-session receipts (`named_root_bind`, `execution_observe`,
`verification_record` and `remote_verification_record`) are stored in
`work_operation_results`, beside the `verification_bind` rows an earlier build left, as `host_<operation>` rows, each an envelope that
names its project, session, operation, idempotency key, intent and result. An
exact retry reads a preserved historical receipt first, then the work receipt.
Their intent and result payloads use canonical bytes. Intent fingerprints
enforce retry equality; uncompared payload checksums are not stored. The resource-lease engine and its
table are removed; existing audit records remain readable. Each projection and
its audit event commit together. Replacement host connections atomically
rotate `control_connections`, making requests from a still-live predecessor
fail closed.
Store-scoped policy administration uses a separate
`control_policy_operation_results` table because operator updates do not belong
to an agent session. It compares the complete normalized retry intent, decodes
the exact stored receipt, and commits it in the same transaction as policy
activation.
The caller's wall-clock retry time is attribution rather than intent, so a
lost-response retry can replay the original receipt after restart even when
the original compare-and-swap policy id is no longer the active head.
`doctor` checks that the redundant row bindings of all these tiers agree with
the records they project, and that each stored record decodes. It derives no
record id from bytes and treats no checksum as a corruption check. The
fingerprints it does recompute and compare are of content: a stored control
observation's intent is re-fingerprinted from its input and must match the
intent fingerprint the row carries, which is the same comparison a retried
operation makes before it replays the stored receipt. The retained
`control_changes` index is a passive audit trail, separate from work-context
delivery. No current turn operation appends to or delivers it.

`control_changes.task_cursor` is dense and local to one control anchor; an internal
`sequence` is only a SQLite row identity. Ordinary open refuses different-build
schemas before mutation; explicit [full-store migration](full-store-migration.md)
exports unchanged rows and imports into a new current-schema database. It never
silently renumbers durable cursors. There is no compatibility-task
lifecycle or participant roster. The retained `task_id` field names the scope
of existing host records and memory scopes; it is not a local work item. Full-store export and
import carry these ids and the ordered feed unchanged.
First-class work uses `work_feed_heads` and `work_feed_entries` to allocate a
typed dense `feed_kind + feed_id + position` for project, root-work, and
run-execution feeds in the same transaction as each
object/event. The `project_context_revisions` and
`agent_context_revisions` tables once fenced the grant's context packet.
Nothing reads or updates them now; they are retained, with any rows a store
already holds, until the next planned migration drops them.
Exact work deltas and their staged/confirmed project cursor remain on the
six-operation work protocol. A global row id is internal and never becomes a
work safety cursor.

## Canonical-bytes contract

Windows SQLite disk-file operations use native extended absolute filenames
and the locking `win32-longpath` VFS, including bound `VACUUM INTO` copy
destinations. This covers ordinary opens, advisory reads, diagnostics,
migration and restore copies. The conversion is temporary: logical paths in
manifests, receipts and hashes remain the caller's paths. Invalid Unicode or
unsupported filename capacity is refused; conversion never requires an
existing file. Settled-copy verification percent-encodes the native filename
in an immutable read-only URI and creates no sidecars. Ordinary store reads
and writes retain normal locking and WAL behavior.

The runtime [build diagnostics](cli-and-mcp.md#build-identity-and-doctor-refusals)
hash the same normalized definitions as the admission reference and combine
that digest with the package version and stat-only executable modification
timestamp (`executable_modified`). They add no stored
identity or second admission rule. Doctor refusals have machine-readable codes,
including `projection_repair_required`, `different_build_schema`, and
`corrupt_store`; see the [full code list](cli-and-mcp.md#build-identity-and-doctor-refusals).
Reporting a refusal never performs projection DDL; repair remains explicit.
An unrecognized schema, including an extra index this build does not own,
is not proof of corrupt data. Ordinary open and projection repair both refuse
it and direct the operator to the Engram build that owns the store. Projection
repair reports `different_build_schema` too; it does not convert that schema
or recommend restoring or re-initializing the store. Invalid records under
the recognized schema still report `corrupt_store`.
FTS prefixes alone do not mark an object as rebuildable: only declared objects
and known shadow tables of declared FTS tables qualify. When shadow tables
exist, their FTS owner must match the runtime reference by type, name, and
normalized SQL; orphan shadows or an unrecognized owner refuse before repair.
A missing or plain-table FTS owner without shadows remains eligible for
explicit projection repair, as do changed shadows of a recognized FTS owner.
Repair refuses a
zero-byte or empty SQLite file with `store_not_initialized`, without creating
a schema; initialization remains an explicit `engram init` operation.

Objects serialize as RFC 8785 (JCS) canonical JSON, UTF-8, so equal content
has equal bytes. An object's id is a random UUID minted when it is stored; the
storage key is that id and links hold it. The id never depends on the bytes,
so no link needs rewriting when a record is re-expressed, and a whole store
changes format by [plain JSON export and import](full-store-migration.md)
with ids unchanged. Ids written before this rule are 64 hex digits and stay
valid as opaque strings. A SHA-256 over canonical bytes is a content
fingerprint for comparing content — idempotency intents, snapshot bodies,
report bytes — never an id, a link, or a corruption check: SQLite guards the
bytes on disk, and `engram doctor` checks that stored rows decode and agree.
Executable records require the exact current schema; state changes mint new
objects and never rewrite old ones.

Normal open remains fail-closed when the active control-policy head (selector,
projected and canonical bytes, authority binding, structural shape, maximal
epoch, epoch-1 transition, or selected rule set) is corrupt. `readiness`,
policy activation, projection maintenance (`doctor --repair-projections`,
`--build-note-search-index`, and applicability-index maintenance), `doctor`,
and `engram doctor --recover-policy` traverse and verify the complete immutable
predecessor chain. `engram doctor --recover-policy` is a distinct
diagnostics-only path for policy-head or policy-chain corruption. It uses an
existing-file,
read-only/query-only SQLite connection and returns a typed report rather than
a `SqliteStore`, so no schema setup, host-path binding, service, grant, work,
or mutation surface becomes reachable. It checks the active binding and every
version's canonical policy, authority, and selected rule set, then names each
invalid record and advises restore or explicit operator inspection. It never
chooses, repairs, or rewrites the active head.

The first-class work schema stores the current build marker declared in
`src/schema.rs`. Open preflights that marker before any DDL and refuses a
store created by a different build without mutation.
Open reads all of its preflight probes from one snapshot. A new store's core
schema, initial control policy and work schema commit in one transaction, so
no opener ever sees part of a store. A writable open takes an exclusive lock
on a sidecar file beside the store, `<store>.open-lock`, before SQLite opens
the store file. The lock holds across threads and processes, and the open
gives it up as soon as the store is in write-ahead-log mode with its schema,
before the rest of its setup. So only one opener at a time switches a new
store to write-ahead logging and initializes it. For a store that already
has both, the open holds the lock through its preflight probes, so writable
opens of one store are briefly serialized. When several openers switch and
initialize a new store at once,
SQLite on Windows can refuse every one of them with its locking-protocol
error, again and again. Another opener waits for the lock within the open's
one-minute lock wait, then refuses as a busy store, safe to open again.
The open releases the lock explicitly, and the sidecar file holds no data
and is never removed. The sidecar is named after the file the store's path
resolves to, so a link to the store or to its directory names the same one.
A link at the store's own name is followed even before its target exists,
so the name does not change when SQLite creates the store through it. A
hard link names another sidecar. A sidecar this process may only read is
locked through a read-only handle. Where no sidecar can be had, in a
directory that does not exist, that is a file or that cannot be written, or
the file system cannot lock it, or cannot lock it through a read-only
handle, the open goes ahead without the lock. A path SQLite would refuse is
refused before any sidecar is made, and a path that names a directory,
which SQLite refuses to open as a store, takes no lock and gets no sidecar
beside it. Neither does a filename that starts with `file:`, which SQLite
reads as a URI naming another file; on Windows a store's filename is always
an absolute native path, never a URI. Read-only opens, readiness, store
copies, the backup's staged copy and migration staging take no lock. A
build without this lock does not take it, so an older build's open is not
kept apart.
Read-only opens can still meet SQLite's locking-protocol refusal when they
start just as another opener switches a new store to write-ahead logging.
An opener that still finds the
store initialized under the write lock starts its open again once, against
that store. The switch to write-ahead logging, which SQLite refuses at once
while another connection holds a lock, is retried within the busy timeout.
SQLite's locking-protocol refusal (`SQLITE_PROTOCOL`), which it returns after
about ten seconds of failing to begin a read on the write-ahead log, ends an
open attempt: the open rolls back the transaction the attempt had open and
starts again from its first probe, separately from the restart above; that
probe checks again whatever earlier steps of the attempt committed. It starts
again for as long as its own lock wait lasts, never ending at SQLite's first
ten seconds: the one-minute wait of an ordinary open, the allowance of a
host's work-session call, the deadline of a store copy. When the refusal ends
an open, once that wait is over, its message names the step it ended
(`probe_snapshot`, `connection_settings`, `journal_query`, `journal_switch`,
`cold_initialization` or `store_setup`), and after starting again also the
step that ended the first attempt; it is classified as a busy store, safe to open
again. A write transaction after the open does not start again on this
refusal.

Work-note writer admission uses one monotonic one-minute contention window
across session registration, focus, attempt recording, note capture and result
recording. Each `BEGIN IMMEDIATE` from autocommit uses SQLite's native busy
handler for the remaining window, then restores the connection's prior
timeout before running the transaction body (one minute for ordinary store
opening). There is no manual retry loop;
transaction bodies, commits, words and transport calls are never replayed by
this wait. Other work words retain their ordinary admission timeout.
The window starts after store opening and does not guarantee response latency.
The injected MCP deadline belongs to the agent runtime; Claude's runtime
deadline is unknown. A timeout after sending can leave a server operation
running, so its outcome must be inspected before retrying.

Every busy, locked or not-autocommit work-mutation acquisition refusal carries
its SQLite primary and extended codes, reason, elapsed acquisition time and
available wait budget. Its certainty says only that this transaction did not
start: earlier transactions of the word may already have committed. Once a
`note`, `gate`, or `update` core mutation (including `engram work core update`)
has committed, the command retains its actual durable identity through response
finalization. If result recording, guidance, focus selection or receipt
enrichment then fails, it returns success with `outcome: committed`, the
committed identity (the evidence locator for `note`/`gate`, or the committed
target ref and returned revision, raised or cleared blocker selector, reopened
run and generation, claim/waiver, rejection, detached root, or
evidence/checkpoint locator for `update`), `response_unavailable` (phase and
bounded error class), and an exact supported readback (`engram work show REF
--note LOCATOR` for `note`, `gate`, or `evidence`, or `engram work show REF`
for other `update` operations). It omits unavailable claim, obligation and
focus assertions rather than substituting empty state. Core mutation failures
still return errors, and a registration or attempt alone never proves the
requested mutation committed. The available budget is the remaining note window
or the connection's ordinary timeout. Genuine SQLite lock text remains visible
to relaying hosts. Replaying the same explicit note intent uses existing
idempotency; a new call is not necessarily that intent. Inspect existing notes
and state before a fresh retry. Waiting changes neither the caller's time nor
its revision, claim or fence basis. No durable record or projection changes.

Once both core and work schemas are current, open takes the read-only fast
path: it verifies required durable objects, columns, policy rows, and host
path identity without starting a write transaction when every rebuildable
projection is also present. A current store can be
opened through a SQLite read-only connection; only explicit repair needs the
schema write lock. If a current-version durable state table is missing or
has the wrong SQLite object type, open refuses before any DDL rather than
recreating erased claims, feeds, authority, idempotency, or staged delivery state.
Missing or malformed declared indexes, triggers, FTS tables, or derived tables
also refuse ordinary open without mutation. `engram doctor --repair-projections` is the
explicit operator path: it compares the live schema with the compiled static
schema reference (verified for exact equality against a fresh store in unit
tests), verifies the full control-policy chain,
recreates every declared rebuildable object, reconstructs project-memory state
and work projection tables, recreates disposable project-memory advertisements
empty, repopulates FTS from verified durable rows in one transaction using a
256 MiB SQLite maintenance page cache (`PRAGMA cache_size = -262144`, shared
across the projection-maintenance openers: `--repair-projections`,
`--build-note-search-index`, and verification-applicability index maintenance).
By default it checks only what rebuild itself enforces (refusing unprojectable
restored records, evidence or observations and running the verification-evidence
compatibility census when first establishing the applicability barrier) and
skips the exhaustive `verify_all` audit (`full_audit: "not_run"`).
Pass `--verify-all` alongside `--repair-projections` to run full integrity
verification inside the repair transaction (rolling back if it fails), or run
plain `engram doctor` separately afterward for a post-repair audit on a later
read snapshot. Missing or malformed durable tables are
never recreated. Core schema preparation precedes work projection reconstruction,
including the imported-evidence partition. Durable memory-head validation and
memory FTS/state reconstruction then use that rebuilt partition; retained foreign
originals remain excluded from native readers. Invalid durable heads still refuse
the entire transaction without rewriting them. A restored record, restored evidence object or observation that cannot be
projected (it does not decode, its generation is out of range, its work item
is missing, or its row breaks a constraint), or a full-audit finding (such as
a restored planning-basis mismatch) when `--verify-all` is passed, is named as
a typed finding such as `work_restored_evidence:ID:missing_item`, once, while
every other row is still checked; the repair then refuses and rolls back,
committing nothing, reporting no healthy result and deleting no data. An integrity refusal
includes the invalid-record labels as well as counts; the failed repair rolls
back its rebuildable changes too.

The read-only `--recover-policy` path cannot run SQLite crash recovery. When a
non-clean shutdown leaves a WAL that SQLite itself must recover, diagnostics
fails without mutation; the operator must stop writers and preserve a
byte-consistent database-plus-sidecar copy before retrying inspection.

Pending project-feed cursors and opaque acknowledgement tokens bind the exact
canonical agent change page that was delivered. Replay returns those stored
bytes while the page remains pending, including after a task-binding change.
Changing work focus to a different item discards the pending page without
advancing the confirmed cursor; the next changes call restages from that cursor.
See the [serialized host recovery recipe](../host-checklist.md#recover-a-host-delivery-after-an-invalid-ack)
for the exact-replay boundary. Fresh staging is an exact
compare-and-swap over the confirmed cursor, absence of another pending page,
focused work id, and bound task. The current schema also requires verified
work-id and relation-fingerprint bindings on every work-event feed entry,
normalized catalog projections, typed verification/environment evidence, and
obligation state. Operational work reads trust atomically maintained local
projections (`work_items`, `work_runs`, `work_claims`, `work_root_executions`,
`work_root_members`, `work_prerequisites`, `work_blockers`, and the
`work_task_sync_evidence_imported` partition key) directly without secondary
canonical `objects` cross-checks, while `engram doctor` verifies every item,
run, claim, root, partition, and relation projection against canonical history
(see [local database trust boundary](security-and-trust.md#local-database-trust-boundary)).
Every work mutation rechecks inside its write transaction that durable
schema metadata still names the generation understood by that opener.

Projection blobs have an explicit per-column convention. Mutable
work/run/item/seal projection blobs are semantic serde projections; their
canonical source object is stored in `objects`, and integrity checks compare
decoded meaning plus the bound object id. Changing that convention requires
changing its verifier at the same time.

Decoded meaning is not the whole comparison: integrity verification also
requires every member a stored value carries to survive being written back by
its type. A member the type fills in when it is absent, and always writes
back, is accepted whether it is stored or omitted; a stored member the type
drops on writing is not: an unknown member, an empty value of a member the
type skips when empty, or a `null` for one it skips when absent. A
completion seal shows the case: among the members it skips when empty are
its `obligations` and `environment` lists (with `foreign_workspace_changes`
and `required_child_resolutions`; `acceptance_evaluation` and `landing` are
skipped when absent), so a seal stored with an explicit `"obligations": []`
or `"environment": []` decodes to the same seal yet does not survive being
written back. A non-empty list survives. Integrity verification reports the
explicit `[]` as invalid, naming the side that carries it; `engram doctor`
reports these findings, and `migration import` runs the same verification on
its staged store and refuses to publish it:

| Where the explicit `[]` is stored | Findings for that seal |
| --- | --- |
| The `seal_json` projection in `work_completion_seals` only | `completion_seal:<id>:projection_binding` and `completion_seal:<id>` |
| The canonical seal in `objects` only | `completion_seal:<id>:canonical_representation` |
| Both | All of the above |

Two checks read each seal, its run binding and the comparison of its
projection with the object it names, and either can detect a canonical seal
that does not survive being written back; that finding is reported once per
seal. An ordinary load decodes such a seal without this check, and
verification rewrites neither side.

## Rebuildable and durable projections

Declared indexes, triggers, full-text search (FTS5) content, project-memory
state (`project_memory_state`), the observation index `work_observations`, the
native completion counter `work_native_completion_counts` (including its
independently maintained `native_lifecycle_count`, `latest_lifecycle_position`,
and `latest_lifecycle_event_id` mirror), and the
restored-history projections `work_restored_records` (including its cumulative
`max_explicit_episode` and `untagged_episode_slots` bounds),
`work_restored_coverage` and `work_restored_binding_state` (per-work row and
valid-binding state maintained by `AFTER` triggers and verified by `engram doctor`), and
`work_restored_evidence` are disposable and
rebuilt explicitly from verified durable rows and canonical objects.
Task-sync projections follow the same rule: `work_project_feed_tasks`
(including `is_planning` and its `work_project_feed_tasks_planning` partial
index),
`work_project_feed_coverage` (one row per classified project-feed position, so
a change capture over a position the index lost refuses with
`task_sync_feed_projection_gap` instead of reporting fewer changes),
`work_task_sync_baseline`, `work_task_sync_baseline_heads`,
`work_task_sync_last_noted`, `work_task_sync_withdrawn_notes`,
`work_task_sync_note_first_admissions`,
`work_task_sync_folder_heads` (the ordinary folder route's current head per
project and note selection),
`work_task_sync_reconciliation_active`, `work_task_sync_exchange_operations`,
`work_task_sync_exchange_heads`, `work_task_sync_producing_origin_members`,
`work_task_sync_producing_origin_heads`, `work_task_sync_document_members`,
`work_task_sync_shared_identity_members`, `work_task_sync_graph_nodes`,
`work_task_sync_graph_edges`, and `work_task_sync_graph_heads`. Durable
task-sync membership and allocation tables `work_task_sync_planning_members`,
`work_task_sync_admitted_notes`, and `work_completion_episode_bounds` are recorded atomically with project-feed
planning, restored-record (including `inherited_restored_count` and cumulative restored note totals), and completion-lifecycle (`completed`, `completion_reported`, `reopened`, including `native_lifecycle_count`) appends, verified by `engram doctor`, never reconstructed by
`--repair-projections`, and backfilled once during explicit `engram migration
import` when converting a pre-fence export that predates them (with exact row
counts reported in `ImportReport.backfilled_tables`). Canonical
enrollment, import and exchange records retain their IDs and bytes; rebuilding
these views grants no execution or publication authority.
Disposable project-memory advertisement bookkeeping (`project_memory_advertisements`)
is instead recreated empty, causing a harmless memory reannouncement and renewed
memory-list guidance. A row that cannot be rebuilt is named and refused as
described above, never silently dropped. `engram doctor` checks each full-text
table (the memory index and the work catalog) read-only and in time
bounded by the table's size: one pass over its stored text binds every row to
its memory head or work item, naming a changed, repeated or missing row and
any orphan, and SQLite's own `integrity_check` of the table compares every
posting with that text. A row whose key or text is not text (NULL, a number
or a blob) is such a finding too: an orphan when its key is not text, a
binding finding when its text is not. A table too damaged to read is reported once, never as
every row gone missing; a busy, I/O or other operational failure is an error,
not a finding. Runtime heads, status,
claims, feeds, ordering, and idempotency tables are durable parts of
the exact-current SQLite store: current writers validate their canonical and
relational bindings, but `--repair-projections` never reconstructs them from
`objects`. Damage there requires restoring a verified current backup.

Ordinary existing-item catalog refresh locates FTS rows with a quoted MATCH on
the item's immutable short reference, filters by exact work UUID, and deletes
the matching rowids before inserting the replacement. This index-assisted
lookup depends on the reference's trigram posting lists and candidate rows,
with worst-case O(N) in the catalog size; other items may mention the same
reference. It is not a constant-time or bounded locator. If no matching UUID
row is found, the existing UUID-scan deletion remains the fallback, O(N) in
the catalog size.
That includes missing rows and a row whose text lost its short reference.
Creating a root or decomposing children mints fresh work UUIDs and inserts their
FTS rows directly, without looking up or deleting prior FTS rows.
Duplicate or orphan rows remain covered by doctor's exhaustive checks; a
partially damaged duplicate that lacks the reference may survive an indexed
refresh and require explicit repair. Neither schema nor projection derivation
changes for this lookup optimization.

Current work projections are checked by `engram doctor` against canonical typed
work events: exact item/run/root/claim/handoff/blocker snapshots, prerequisite
and blocker-event bindings, evidence/run bindings, completion seals, dense feed
heads, typed feed membership, and cross-feed order.
Every integrity entry point holds one read transaction across its canonical
and projection checks, reusing a caller's existing transaction or savepoint.
This includes standalone work verification used by graph snapshots and the
diagnostics-only control-policy recovery path. Commits after the first read
cannot change the remaining checks or produce mixed-state corruption findings.
Doctor's `verified_snapshot` disclosure names the actual store-wide immutable
object count and the selected project's named dense feed head position from
that same snapshot. These are diagnostic context, not a replay or authority
token; other diagnostic sections may reflect later reads. The `checked` counts
also include projection checks and need not equal the snapshot's object count.
Non-holder `WorkObservation` objects bind the canonical planning state they
observed and a non-holder attribution marker. Their `work_observations` index
is rebuildable; verification checks its exact bindings and dense per-item
sequence. They belong only to the project/root feeds, not execution evidence
or the run feed, and repair never promotes them into completion authority.
Projection equality decodes both the projection and its verified canonical
source into the same domain type and compares every field structurally.
An omitted serde default and its writer-serialized explicit value are equal,
including after a writer refreshes a projection without appending an event.
One shared representation guard also requires every present JSON member to
survive typed re-serialization unchanged, recursively. Unknown members and
alternate scalar spellings (such as a timestamp offset instead of the writer's
`Z`) are refused, not silently discarded or normalized. Projection bytes are
decoded directly into the domain type before JSON normalization, so duplicate
known members are refused before a `Value` could collapse them. Hash, kind, relation,
and authority bindings are still verified independently; neither verification
nor repair rewrites canonical objects to fill those defaults.

Ordinary lifecycle mutations update canonical history and local item/run/root/claim
and relation projections atomically under the write lock, trusting local
projections operationally without re-verifying historical canonical objects on
hot reads and writes (see
[local database trust boundary](security-and-trust.md#local-database-trust-boundary)).
Exhaustive canonical-vs-projection reconstruction remains an explicit `doctor`
and recovery check.

Completed `work_protocol_attempts` retain their request fingerprint and exact bounded
caller-visible response, but discard the inferred basis. The doctor decodes
each retained response other than a completion result, and each
`work_operation_results` receipt of an operation this build runs, as its
operation's type; see [full store migration](full-store-migration.md#import).
The 12 KiB protocol ceiling keeps exact lost-response replay bounded without
retaining unbounded history or memory bodies. The `local-process-` prefix is
reserved for generated process-default work sessions; a `local-process-v1-*`
id may be reused for seven days, after which the caller must omit
`--session-id` to receive a fresh process default. Live caller,
planning-actor, and handoff-recipient actor session ids are at most 64 UTF-8
bytes; longer values refuse before
store effects. The same live length-only admit applies to
graph-snapshot save or load operator actors, control-policy
administrator actor sessions, and project-memory remember, forget, full, or
list callers. A caller-supplied catalog `held_by` filter is length-admitted
the same way: that is live filter admission, not validation of a persisted
claim holder. A persisted claim holder used only for comparison is not
length-admitted.
Historical stored ids are not rewritten. Creating a new process-default session atomically removes at
most 64 index-selected inactive session rows and their attempt rows. The
retention indexes are declared rebuildable projections repaired by
`doctor --repair-projections`; staged delivery, pending attempts, explicit task
bindings, and live claim or handoff authority are fail-closed exclusions.

A refused completion retains one pending attempt row with its request fingerprint,
work target, and current live basis, but no result. Recovery guidance and its
bounded obligation page are rebuilt in one read transaction. A retry may
compare-and-swap that basis to a later claim epoch for the same target; it
cannot reuse the caller key after focus moves to another item. Completion
checkpoint cut selection and append share one immediate transaction.

## Durability modes

WAL mode, bounded busy timeouts, short transactions, and atomic claims/CAS
provide `local`: SQLite is the complete canonical local source of truth.
A verified restore-only copy at a configured target provides
`local_backed_up`: a full-store copy, or a deterministic work-graph recovery
snapshot with manifest hashes and a previewed, tested restore path. The shipped
[work-graph snapshot](work-graph-snapshot.md) carries the manifest that
`BackupAdapter.put` expects and atomically recreates an empty project
store after strict preflight. Until a
configured copy and `doctor` freshness reporting ship, it is a recreation and
hand-carry artifact, not `local_backed_up`. The
[off-host backup](off-host-backup.md) brief designs both copy kinds, the
configured target and the rule for the claim. External storage is optional
and never required on the hot execution path.

The selected [Git task-sync design](git-task-sync.md) exchanges task text on
the ordinary code branch while SQLite remains canonical on each host. The main
checkout alone exports and imports; linked worktrees omit the tracked task
files while sharing the local store. Local project-feed progress selects
outgoing changes, and imported Git commits identify incoming progress. An
external agent merges divergent text; Engram validates and atomically imports
the final graph as attributed versions and events.

Live claims, delivery state and agent-private scratch remain local. Independent offline hosts can both write, so this exchange does
not provide global execution exclusion. It requires no writer epoch, remote
startup check, scheduled push or background network service. The prior
sequential `portable` handoff, dedicated-ref transport and remote-head CAS
proposal is superseded for this workflow. The explicit
[task-planning directory profile](task-planning-text.md) is shipped; Git exchange
remains planned. Task sync is separate from full-store backup, restore and
migration.

Generic JSONL export remains interchange only and is not automatically a
backup of record. The recovery snapshot is a separate versioned contract with
referential/projection integrity checks. Safe defaults differ by artifact. A
generic export and the [work-graph snapshot](work-graph-snapshot.md) leave
out `restricted` bodies unless explicitly widened; the snapshot carries a
body labelled `secret-ref` as written, without dereferencing it, and its
load side always turns a restricted body into a placeholder. A whole-store
copy carries every row, as [off-host backup](off-host-backup.md) sets out.

## Task projection and deferred cross-host coordination

The selected task projection uses editable task documents under `.engram/`,
not a replica of append-only canonical objects or a transferable live SQLite
store. Immutable stored records retain their bytes and minted ids; imported
changes produce attributed new versions. Shared note bodies are opt-in, and
live execution authority never comes from task text. Concurrent cross-host
claims and global coordination remain deferred. See
[spec §3.2](../spec.md#32-optional-git-task-sync),
[spec §3.3](../spec.md#33-deferred-concurrent-cross-host-coordination), and the
[roadmap](../roadmap.md).

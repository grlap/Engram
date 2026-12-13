# Storage and Integrity Review

Focus on canonical objects, exact-current SQLite definitions, transactions,
and explicitly rebuildable projections.

Apply the [local database trust boundary](../../docs/features/security-and-trust.md#local-database-trust-boundary).
Trace application writers, interruption and repair paths. Avoid tables,
triggers or repeated reads solely to detect arbitrary manual edits.

## Check

- A record's id is a random UUID minted when it is stored, and a link holds
  that id. Nothing derives an id from bytes, so flag a read that re-derives one
  or compares one against content. Ids stored before this rule are 64 hex
  digits and stay valid beside minted 32-digit ids.
- A SHA-256 over RFC 8785 UTF-8 canonical JSON is a content fingerprint, used
  only where content is compared: idempotency intents, snapshot bodies, build
  identity. For canonical records it is never an id, a link, or a corruption
  check — SQLite guards the bytes on disk. (Separate from this canonical-record
  rule, Greg approved one narrow on-disk SHA-256 exception on 2026-12-01 for
  recording a SQLite backup artifact's digest at capture and verifying it
  against its manifest digest during explicit `engram backup` (`push`,
  `status --check-target`, `fetch`, `restore`) and `engram restore` operations
  (never source/build/workspace inputs, executables, or ordinary files).)
- No digest is pinned in source or tests. The current-schema reference is a
  compiled static normalized SQL inventory verified for exact equality against a
  freshly initialized in-memory store by a unit test (avoiding per-process
  `:memory:` DDL compilation at runtime); all other reference state is derived
  at runtime from the same writer being checked.
- Established stores whose markers or durable shapes differ from the running
  build are refused before mutation; only explicitly rebuildable projections
  may be recreated from verified retained state.
- Immutable rows cannot be silently updated. Reinserting the same record under
  its own id is idempotent; different bytes under a taken id is a hard failure.
- Multi-step writes that define one domain transition are atomic.
- Concurrent local processes use WAL/busy handling deliberately; claims are
  lease/CAS operations and exact idempotent retries return the original result.
- Event cursors are monotonic ordering positions, not record ids;
  packet fingerprints compare content and are not delta cursors.
- Safety-relevant mutable transitions remain auditable through immutable events;
  exact-current operational tables are restored from a verified backup.
- SQLite foreign keys and required uniqueness constraints are enabled.
- Only declared indexes, triggers, FTS content, and derived projection tables
  are repaired in place: `project_memory_state`, `work_restored_records`,
  `work_observations`, and `work_restored_evidence` are reconstructed from
  verified retained state; disposable `project_memory_advertisements`
  bookkeeping is recreated empty. Durable heads, live execution status and
  delivery state, claims, ordering, authority, and idempotency state are never
  rebuilt.
- Schema changes are made in place, guarded by the generic different-build
  refusal, and every marker stays 1 until release. A pre-change store is
  refused rather than interpreted, and moves over by a whole-store JSON export
  and import that carries its ids unchanged.
- Backups/exports are not confused with distributed sync or guaranteed erasure.
- SQL uses parameters; paths and database creation cannot escape caller scope.

Flag a check that presents a canonical-record content fingerprint as if it were
a record's identity, or claims recomputing a canonical-record fingerprint
detects store corruption (outside the narrow Greg-approved SQLite backup-copy
integrity exception).

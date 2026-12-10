# Architecture Review

Focus on domain boundaries, dependency direction, and local-versus-published
state.

For a new mechanism or a significant behavior change, the item states the goal, the observed problem, the proposed behavior and its cost before code. The project coordinator chooses the design reviewers before code; they check necessity, simpler existing alternatives, real host behavior and possible damage to functionality. Do not require protection for hypothetical scenarios; a severity label is not evidence. Do not dismiss a concrete correctness defect merely because no incident has occurred. Small fixes use ordinary review only.

Every new check, audit, validation or full read names its production caller and the operation that triggers it. A check reached only by tests or by a command added for itself is a removal finding. On an ordinary path (sync, export, import, exchange, evaluate, done), a full snapshot/read of unchanged task documents or history, or one process per document when the existing delta suffices, is at least a Medium finding. An explicitly required initial/bootstrap read, reading the changed set, or a full read inside an explicitly needed audit that never runs on an ordinary path is not a finding by itself; one process per document is. Batching does not resolve an unneeded read; remove it.

## Check

- Domain meaning must not depend on SQLite, CLI, MCP, or proprietary tracker
  types.
- Canonicalization owns bytes and identity only; storage owns transactions and
  retrieval; adapters own external side effects.
- Local task state may hold an external reference but must not become a shadow
  copy of the organizational ticket.
- A stable project identity must select one host-local store across sessions
  and worktrees; task memory is shared while agent scratch stays private.
- Durable level state/change history belongs to Engram; host mailboxes are
  edge notifications and must not become the authoritative task record.
- One captured record should drive deltas, handoffs, and report inputs rather
  than creating another independently maintained status ledger.
- Report generation and report publication remain separate transitions.
- Deferred team sync or proprietary behavior must enter through ports rather
  than leaking assumptions into V1 core records.
- New shared types should have contract comments explaining lifecycle,
  ordering, failure, and ownership invariants.
- Flag modules that mix unrelated concerns or make rebuildable projections
  authoritative.
- **Absolute ban on file hashing (`source_id` only):** Report as High/Medium,
  for removal or rewrite, any code or design that hashes files or executables
  on disk (such as reading `std::env::current_exe()` or binaries/workspace files
  to compute SHA-256). Only `source_id` is allowed for source/build/input
  identity; default answer is no — escalate to the developer (Greg) if an
  exception is ever thought necessary (Greg, 2026-11-30). Sole Greg-approved
  exception (2026-12-01): recording the SHA-256 of a SQLite backup artifact at
  capture and verifying it against its manifest digest during explicit
  `engram backup` (`push`, `status --check-target`, `fetch`, `restore`) and
  `engram restore` operations (never source/build/workspace inputs, executables,
  or ordinary files).
- **Absolute ban on executable stamping:** Report as High/Medium, for removal or
  rewrite, any compile-time `build.rs` stamping, post-build binary patching, or
  runtime executable stamping (default answer is no — escalate to Greg for any
  exception, Greg, 2026-11-30).

Do not flag small modules merely because an alternate arrangement is possible.

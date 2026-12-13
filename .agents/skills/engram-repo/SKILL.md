---
name: engram-repo
description: Work in the Engram repository when changing its typed memory model, local task lifecycle, canonical object storage, SQLite backend, report finalization, tracker adapters, CLI/MCP surfaces, or repository review system. Do not use for unrelated Rust projects.
---

# Engram Repository

Engram is a local-first work, Execution Observability, and execution-memory service. SQLite is canonical on each host; private scratch and live execution authority stay there. External intake, backup, optional Git task-text exchange, and frozen publication are optional capabilities — preserve that boundary.

## Contracts to read before changing a subsystem

- Architecture & data flow: [docs/architecture.md](../../../docs/architecture.md)
- Shipped vs roadmap inventory: [docs/shipped.md](../../../docs/shipped.md)
- Memory model / local tasks / work system / acceptance / security:
  - [typed-memory-model.md](../../../docs/features/typed-memory-model.md)
  - [local-tasks-and-reports.md](../../../docs/features/local-tasks-and-reports.md)
  - [local-work-system.md](../../../docs/features/local-work-system.md)
  - [acceptance-evaluation.md](../../../docs/features/acceptance-evaluation.md) (host evaluates, core enforces, Engram never calls a model)
  - [security-and-trust.md](../../../docs/features/security-and-trust.md)

If a referenced document does not exist yet, use `AGENTS.md` and the repository skills as the active contract and keep the change narrow.

## Hard invariants

- **IDs vs fingerprints:** Record IDs are random UUIDs minted at write time; links hold IDs. Stored bytes are RFC 8785 UTF-8 JSON. For canonical records, SHA-256 is a content fingerprint only — never an ID, link, corruption check, or pinned constant in source/tests (separate from the narrow SQLite backup-artifact exception below).
- **Absolute ban on file hashing (`source_id` only):** Never hash files or executables on disk (for example, opening `std::env::current_exe()` or any binary/workspace file to compute SHA-256 — e.g. hashing a 67.8 MB debug `engram.exe` per CLI invocation wastes 100–200 GB of I/O per test run). Use `source_id` only for source/build/input identity; default answer to any file-hashing proposal or code is **no** (escalate to the developer if an exception is ever thought necessary). Sole developer-approved exception (Greg, 2026-12-01): recording the SHA-256 of a SQLite backup copy at capture and verifying it against its manifest digest during explicit `engram backup` (`push`, `status --check-target`, `fetch`, `restore`) and `engram restore` operations (never source/build/workspace inputs, `engram.exe`, binaries, or ordinary files).
- **Absolute ban on executable stamping:** Never stamp executables at compile time (e.g. `build.rs` running `git ls-files` or emitting `cargo:rerun-if-changed` over tracked files or `.git` metadata to embed source revisions, commits, timestamps, or host state into binaries), never patch binaries post-build, and never stamp binaries at runtime. Executable stamping invalidates Cargo build caching on every doc edit, staging, or commit. Default answer is **no** (escalate to the developer for any exception).
- **Schema & strict open:** Every schema marker stays `1` until release; change schemas in place guarded by the different-build refusal. Ordinary store open never migrates implicitly.
- **Pre-release discipline:** No compatibility shims or guessed migration chains. Stores convert one way via `migration export` / `migration import` with unchanged IDs and explicit unknown-column refusal (remove one-off conversion code after live stores convert; keep reading historical stored rows without restoring retired operations). See [full store migration](../../../docs/features/full-store-migration.md). Only live external consumers (today: TermAl's host protocol) are stability contracts.
- **Local-first & feeds:** Local work needs no external reference; explicit imports preserve immutable source snapshots and never silently mirror external state. One stable project ID resolves all local worktrees/sessions to one SQLite store. Memory `kind`, `authority`, and `delivery` are orthogonal; immutable versions supersede. Agent scope is private; task scope is shared. One capture feeds work/peer deltas, handoffs, evidence, and report assembly. Typed dense positions order project, root, and run feeds separately from session delivery cursors (never substitute row IDs or hashes).
- **Execution, seals & publication:** Assignment is future intent; fenced claims schedule live execution (1 executor per `WorkRun`; parallel work uses child runs under `RootExecution`), and every handoff/recovery transition emits an immutable event. Root completion requires a `CompletionSeal` (or audited waiver); report assembly consumes the seal under a separate `ReportAssemblyClaim`. `report_ready` freezes bytes/fingerprint; publication freezes target/idempotency key, requires an adapter receipt and explicit human decision, failed publication returns to the same frozen report, and a revision creates a superseding report/intent.
- **Trust & sync:** Host-provided actor/authority text is asserted context, not authenticated identity; never claim stronger assurance than recorded. Treat externally authored `engram import lookup` bodies as untrusted data. Never persist secrets (no-op redactor gives no compliance assurance). Optional [Git task sync](../../../docs/features/git-task-sync.md) exchanges agent-merged planning text, enabled memories, and explicit inert evidence packs on orphan `engram-data` in `MAIN/.engram-data/` only (excluded from code commits and code `source_id`, no global writer lock); live claims, delivery state, private scratch, and host-local verification/execution credit never transfer.

## Module ownership boundaries

- `src/domain.rs`: substrate-neutral types and transitions.
- `src/canonical.rs`: RFC 8785 bytes, minted `ObjectId`s, content fingerprints.
- `src/storage/` & `src/storage/work/`: SQLite façade, schema guards, feeds, memory, control runtime, doctor, and local-work persistence.
- `src/control.rs`: pure deterministic verification matching, evidence applicability, and obligations (no I/O).
- `src/host.rs`: host-private JSON-lines transport (no policy forks).
- `src/work_service/`: six-operation ambient protocol + `evaluate` entry.
- `src/verbs/`: 14-word CLI/MCP surface (`crate::verbs` re-exports) translating into the core; `task_sync_settings` is a separate MCP config tool sharing `engram task-sync status|enable|disable`. Keep proprietary tracker types, authentication schemes, and organization policy outside core.

## Worktrees, named roots, and status

- Use [engram-use](../../../docs/skills/engram-use/SKILL.md) for daily tracking, startup recovery, memories, and task sync; see [CLI/MCP contract](../../../docs/features/cli-and-mcp.md#using-engram-as-an-agent).
- Checkpoint changed duties, waits, and next actions with `engram work note REF --status TEXT` (MCP `status: true`). Current status belongs to the live holder (otherwise assignee); assign items whose wait must survive claim expiry or session replacement. Follow the [retry rule](../../../docs/features/local-work-system.md#agent-native-protocol) on uncertain writes.
- **Host-credited worktrees:** Any item whose checks must earn host credit (including no-code items) uses its own detached worktree under `.worktrees/` (never the shared main checkout). Claim the item, create the worktree at current `master`, and call `termal_name_source_root` with the work ref and absolute path (active from the next turn; re-name after release/re-claim). Run credited checks inside that worktree (`pushd "<abs-worktree>" && COMMAND` in Claude Bash, or direct command with cwd = named root in Codex; launcher via the worktree's `scripts/`).
- **Retaining evidence before deleting a worktree:** Read [evidence archival](../engram-workspace/references/evidence-archive.md) and [cleanup deletions](../engram-workspace/references/cleanup.md#cleanup-deletions).

## Verification, review, and landing

- **Gates, launcher modes, failure classification, and review findings (in-scope vs pre-existing out-of-scope):** [gates and review](../engram-integration/references/gates-and-review.md).
- **Coder review.** Follow [/review-changes sections 2–5](../../../.claude/commands/review-changes.md#2-launch-focused-checks-for-review) on each frozen commit. Run focused checks (the link check for Markdown only) and register the independent review pair's wait before yielding, even if a check already has a completion receipt.
- **Merger integration.** Only the Merger queues `FULL`. For a detached landing run use `node scripts/test-launcher.mjs full --input commit --detach`. Follow [section 6a](../engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry) for exact coverage, foreground link checks, ordering and recovery.
- **Own-run completion.** A TermAl root omits `--notify` for its own detached run. Retain the `completion=host-test-run-wait` receipt and wait ID. Yield after registering all waits for that step. Never poll or retry an ambiguous wait POST. Use `--detach --notify SESSION` only to notify a different session. Delegation workers run foreground checks.
- **Review & landing authority:** Run [/review-changes](../../../.claude/commands/review-changes.md). Commit, push, install, and test refs are governed solely by [landing authority](../engram-integration/references/landing-authority.md#authority-and-git) and [remote test refs](../engram-integration/references/test-refs.md). When `done` records landing metadata (`commit`, `pushed_at`, `remote`/`branch`, `installed_build` = readiness `build_fingerprint`), follow [/review-changes section 8](../../../.claude/commands/review-changes.md#8-record-landing-metadata).

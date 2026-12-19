# Engram agent instructions

**Trust existing systems. Solve observed problems.**

Reviewers identify a concrete failure and its impact. Architects weigh the benefit of a fix against the complexity it adds. Before adding a check, explain why the existing mechanism falls short and consider whether removing code would solve the problem.

Keep `AGENTS.md` and `CLAUDE.md` identical. Read the applicable skill before acting. Follow the current session's write policy, task restrictions, and host-injected coordination protocol.

At session start and after context compaction or replacement, confirm Engram access, call `next` with `peek: true`, run the unfiltered `memories` command it prints with any printed context generation when the route admits that recording (omit it through a read-only route), follow its continuation commands, read relevant current entries in full before acting, and report failed reads as a recovery gap; see [engram-use](docs/skills/engram-use/SKILL.md#recover-at-session-start-and-after-compaction). Authority to commit, push, install, or restart comes only from this repository's own rules below.

- Track work in Engram via `.engram-project` using [engram-use](docs/skills/engram-use/SKILL.md) (never Markdown TODO lists; never place work refs in source comments, identifiers, docs prose, or user-facing output). Put current status, decisions, and evidence on the item, reusable procedures and roles in skills, and the live multi-host team roster in the single-writer `team-roster` project memory per [Team roles](.agents/skills/team-roles/SKILL.md) and Engram's [authority-role guard](.agents/skills/engram-integration/references/landing-authority.md#explicit-greg-word-roster-authority-guard-install-and-restart) (never hardcode session names in repository files).
- Keep file changes inside this repository and its worktrees. Use Git-ignored `target/`, `.logs/`, and `.evidence/` for scratch, logs, and retained evidence. Never use agent SSH, SCP, or another remote-shell or file-copy side channel (except the narrow S3 pilot rule in [test refs](.agents/skills/engram-integration/references/test-refs.md#s3-pilot-folder-exchange)).
- Before `READY`, the Coder obtains two independent reviews via [/review-changes](.claude/commands/review-changes.md). For [Markdown-only changes](.agents/skills/engram-integration/references/gates-and-review.md#required-landing-validation-by-changed-surface), review suffices. No focused check, link check or `FULL` is required. For all other changes the Coder runs focused checks on the committed input and only the Merger queues the final `FULL` gate.
- Commit, push, and install only within [Authority and Git](.agents/skills/engram-integration/references/landing-authority.md) and [remote test refs and data sync](.agents/skills/engram-integration/references/test-refs.md). They preserve Greg's standing approval and its limits; rebase, force-push, history rewrite, deploy, TermAl restart, and global configuration changes require Greg's explicit word.
- For changes to commit, push, tracker, or approval authority, obtain both projects' coordinators' concurrence (Engram and TermAl) on the exact wording and send Greg the exact wording and consequence. The Merger records the [exact package comparison](.agents/skills/engram-integration/references/review-special-cases.md#authority-text-exact-package-check) during normal integration before pushing. Greg's objection stops the landing. Any widening needs his recorded verbatim word and source.
- Use [workspace safety and cleanup](.agents/skills/engram-workspace/references/cleanup.md#cleanup-deletions) before removing files or worktrees. Never add automated tests that read, pin, or compare `AGENTS.md`, `CLAUDE.md`, or other Markdown prose wording, never add wall-clock timer/deadline tests, never stamp executables (compile-time `build.rs` stamping, post-build binary patching, or runtime stamping — default answer is no, escalate to Greg for any exception), and never hash files or executables on disk (e.g., `std::env::current_exe()` or binaries — use `source_id` only; default answer is no, escalate to Greg for any exception; sole Greg-approved exception: recording and verifying the SHA-256 of a SQLite backup artifact against its manifest during explicit `engram backup` capture, `push`, `status --check-target`, `fetch`, `restore`, and `engram restore` operations — never source/build/workspace inputs, executables, or ordinary files).
- Close Engram work with `done` from [recorded evidence](.agents/skills/evidence-based-delivery/SKILL.md#close-against-the-evidence). Obtain the independent evaluation required by the project's active policy after landing, or on settled evidence for work without a landing.

## Repository skills

Canonical skill bodies live under `.agents/skills/` (and `docs/skills/engram-use/SKILL.md`). Claude discovers the corresponding entries under `.claude/skills/`.

| When working on | Read |
| --- | --- |
| Engram work tracking, startup recovery, memories, or task-sync procedure | [Engram use](docs/skills/engram-use/SKILL.md) |
| Engram architecture, invariants, pre-release rules, worktrees, or `.evidence/` archival | [Engram repository](.agents/skills/engram-repo/SKILL.md) |
| Candidates, reviews, quality gates, test refs, `engram-data` push, cutover, or landing | [Engram integration](.agents/skills/engram-integration/SKILL.md) |
| Workspace limits, non-interactive shell, cleanup deletions, or cross-project feedback | [Engram workspace](.agents/skills/engram-workspace/SKILL.md) |
| Choosing, reviewing or evaluating tests, assessing cost, or triaging review findings | [Test discipline](.agents/skills/test-discipline/SKILL.md) |
| Focused test selection, completion notification, and waits | [Coder test execution](.agents/skills/coder-test-execution/SKILL.md) |
| READY manifests, evidence reuse, atomic criteria, and closure | [Evidence-based delivery](.agents/skills/evidence-based-delivery/SKILL.md) |
| Canonical project-agnostic team roles, single-writer `team-roster`, and stale-READY pre-check | [Team roles](.agents/skills/team-roles/SKILL.md) |
| Session creation, model/role selection, and owner recovery | [Hiring](.agents/skills/hiring/SKILL.md) |
| Multi-session scheduling, handoffs, and shared capacity | [Team coordination](.agents/skills/team-coordination/SKILL.md) |

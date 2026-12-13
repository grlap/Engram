# Required Quality Gates and Review Cadence

These rules govern verification and review; they grant no commit, push, install, or restart authority.

## Required Quality Gates

Before `READY`, the Coder obtains both reviews and, for changes beyond Markdown, selects [focused checks](../../coder-test-execution/SKILL.md) for the changed behavior. The Merger owns [landing validation](#required-landing-validation-by-changed-surface) on the final candidate. Only the Merger queues `FULL`, including for a single package.

Use the [launcher](../../../../docs/development.md#test-launcher) on the clean commit for each stage.
- **Merger landing gate:** `node scripts/test-launcher.mjs full --input commit` — runs the full sequence below on a clean candidate commit with complete `source_id` verified at admission, before, and after execution.
- **Coder review check:** `node scripts/test-launcher.mjs focused --input commit -- COMMAND ARGS...` runs a targeted check.

Full gate sequence (Windows replaces `scripts/test-rust.sh` with `pwsh -NoProfile -File scripts/test-rust.ps1`):
```bash
cargo fmt --check
cargo check --all-targets --all-features
cargo clippy --all-targets --all-features --message-format=json -- --cap-lints warn
scripts/test-rust.sh
node --test scripts/test-launcher.test.mjs
node --test scripts/mcp-dogfood.test.mjs
node --test scripts/control-dogfood.test.mjs
node --test scripts/parity.test.mjs
node scripts/check-doc-links.mjs
```

Run cargo check --all-targets --all-features early as a blocking check. Run Clippy early on each affected platform without promoting warnings to errors. Report its findings with file and line locations, assign their fixes, and fix them next round; Clippy warnings do not block a check-in or landing. Compile errors, nonzero tool failures, builds and tests still block. The Clippy step preserves its actual exit and the run continues after warnings.

### Required landing validation by changed surface

| Changed surface | Required landing validation |
| --- | --- |
| Only regular `.md` prose, instructions, skills or commands (`md_only`) | Two independent reviews of the frozen contribution. No focused run, link check, `FULL` slot or launcher receipt is required. |
| Any other change, including mixed or uncertain scope | Full gate (`full --input commit`) and any other required checks for those changes |

- Classify the complete `--no-renames` diff against the candidate's parent. Every old and new path present must be a regular Markdown file for `md_only`. Additions and deletions qualify. Symlinks, gitlinks, binary content and changes to an existing file's mode require the stronger gate. Markdown code blocks count as prose.
- Reviewers inspect changed links and anchors with the surrounding text. The link checker remains available for diagnosis. A Markdown contribution adds no check to a mixed batch. The normal `FULL` sequence, including its docs stage, stays intact.
- Exported `.engram/project.json`, `.engram/tasks/`, and evidence packs stay in `MAIN/.engram-data/` on the orphan `engram-data` branch and are excluded from code commits and code `source_id` ([task-sync data branch](test-refs.md#task-sync-data-branch)).
- **No wording-pinning tests:** Never add automated tests that read, pin, or compare `AGENTS.md`, `CLAUDE.md`, or Markdown prose wording, or mirror implementation text instead of observable behavior (general-purpose link validation and Git input-identity checks are exempt).
- **No wall-clock timer/deadline tests:** Never add tests that rely on real-time timers, sleeps, or wall-clock completion deadlines (e.g., expecting an operation to finish within 60 seconds). Test timeouts/expirations with an injected or controlled clock, concurrency with explicit synchronization, and performance by counting operations.
- **Absolute ban on file hashing (`source_id` only):** Never hash files or executables on disk (for example, hashing `std::env::current_exe()` or any binary/workspace file with SHA-256). Use `source_id` only for source/build/input identity; default answer to any file-hashing proposal is **no** (escalate to Greg if an exception is ever thought necessary). Sole Greg-approved exception (2026-12-01): recording the SHA-256 of a SQLite backup artifact at capture and verifying it against its manifest digest during explicit `engram backup` (`push`, `status --check-target`, `fetch`, `restore`) and `engram restore` operations (never source/build/workspace inputs, executables, or ordinary files).
- **Absolute ban on executable stamping:** Never stamp executables at compile time (`build.rs`), patch binaries post-build, or stamp binaries at runtime; carry source/build identity externally via `source_id` only (default answer is **no**, escalate to Greg for any exception).

### Recording gates and classifying failures

Record each executed gate once on the held item (bare `engram work gate NAME` always means pass; `engram work gate NAME --failed FAILURE --ref opaque-ref` for failure, using the check command or check name as `--failed` when there is no test ID; add `--work-ref REF` for late gates on completed work without reopening). Never retry intermittent failures until green or skip/weaken tests. Classify every failure in the same turn before asking for any decision:
- **Test / environment defect:** Fix in the current changeset and rerun.
- **In-scope product defect:** Fix on the held item before completion (create a required child only when separate ownership/dependency warrants it, with the failing test as its acceptance criterion, blocking landing on that child when necessary).
- **Pre-existing out-of-scope defect / late failure on completed work:** Record evidence and file an independent root (`engram work add "Follow up …" --accept "<test> passes" --kind bug --label gate`) with provenance; never reopen completed work or attach children to it.

## Review Cadence

Apply the [adopted coordination rules](../../../../docs/agent-pair-workflow.md#adopted-coordination-rules-2026-09-13-revision-1) (the pilot proposal below them is not an operating rule). Run [/review-changes](../../../../.claude/commands/review-changes.md) in the writable parent with two independent read-only `/review-code` leaves (Codex + Claude; at most one Kimi stand-in on recorded outage/limit; bounded execution workers follow the contract in `/review-changes` section 2; see [landing authority](landing-authority.md#authority-and-git) and [review special cases](review-special-cases.md)).

### Review findings

- **In-scope Medium+:** A defect introduced or worsened by the changeset, an existing defect in the specific code or behavior the patch modifies or relies on, or a defect directly breaking one of its items' acceptance criteria. Fix and re-review with both reviewers before closure unless the [limited-impact Medium rule](landing-authority.md#limited-impact-medium-findings) is satisfied. Escalate any outstanding in-scope Medium+ left unfixed to Greg, even if rejected on evidence.
- **Pre-existing out-of-scope:** A defect evidenced against the base commit as already existing in an adjacent path, mode, or recovery flow outside the behavior changed or relied on by the patch, not worsened by it, and not directly breaking its acceptance criteria. File as an **independent root** (never `--under`/`--optional`) with base-commit evidence and provenance — once confirmed out-of-scope by the reviewer or project coordinator, it **does not block landing and needs no exception from Greg** (unresolved scope disputes escalate to Greg).
- **Low / Note:** Unfixed Low is filed as an independent root with provenance; Note needs no action.

### Review scheduling

- Start both reviews on the same frozen commit. For `md_only`, record the review evidence in `READY` and omit the test wait. Otherwise run focused checks in parallel with review, with the foreground fallback in `/review-changes` section 2. A failed required check discards reviews of that input. Include applicable results and both reviews in `READY` without waiting for a `FULL` slot.
- Before coding a new mechanism or significant behavior change, run a read-only design review ([architecture lens](../../../../.claude/reviewers/architecture.md)) during the previous item's gate/review (including Kimi in a security-sensitive design review is case-by-case because TermAl cannot gate Kimi's network tools).
- During a gate/review, do only non-mutating work on the next item (no worktree/index edits or focus changes); use a separate root session/worktree for parallel code items.
- The Merger adopts clean Coder reviews on unchanged carries under [section 6a](review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry) without commissioning duplicate pairs.

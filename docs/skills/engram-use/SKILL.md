---
name: engram-use
description: Use Engram to track, inspect, claim, record evidence on, complete or recover work in any project. Covers operator onboarding, agent recovery, the work protocol and Git task sync between hosts; use a project's contributor skill when changing Engram itself.
---

# Using Engram in a project

Authority to commit, push, install or restart comes only from the consuming project's own instructions, never from this skill. Never write secrets, credentials, tokens, customer data, or private personal data into Engram — cite a file path or vault reference instead (revising or forgetting does not erase history, backups, or exports; rotate any exposed secret).

## Operator onboarding

Only run setup when requested by the operator; report a missing store, home or project binding rather than guessing or initializing one. See [build and setup](../../../README.md#build-and-set-up) and [host checklist](../../host-checklist.md#base-tier).

1. The operator installs from the Engram checkout: `cargo +stable install --path . --locked`, then verifies `engram --version`.
2. Track one `.engram-project` at the project root with a stable project id shared across all worktrees. Without `--project-file`, Engram walks up to the nearest `.engram-project` (not stopping at `.git`); invalid/unreadable markers fail closed, and never fix a missing-marker refusal by creating a second `.engram-project` in a subdirectory.
3. Supply an absolute, local, non-synced store home via `--home` or `ENGRAM_HOME` (no default exists).
4. Supply `ENGRAM_ACTOR_ID` and a distinct persistent `ENGRAM_SESSION_ID` per concurrent logical session (reuse that session's ID on resume, never reuse another session's ID, and never invent `local-process-` IDs).
5. Operator runs `engram init`, then `engram doctor`, and configures host integration and `engram mcp` with the same home, project binding, and identity as the shell. Use injected MCP tools first; otherwise `engram --home <abs-home> work ...`.

## Recover at session start and after compaction

Follow [recovering saved guidance](../../host-checklist.md#recover-saved-guidance-after-compaction):
1. Call `next` with `peek: true` (`engram work next --peek`) — non-advancing orientation; never use ordinary `next` in a recovery hook.
2. Run the unfiltered `memories` command it prints (pass any printed `context_generation` when the route admits recording; omit it on a [read-only child](../../features/cli-and-mcp.md#read-only-mode)), follow continuation pages, and read relevant current entries in full (`memories KEY --full`), even when `changed: false`.
3. Follow full-note locators for clipped statuses before acting on an approval or stop. Report failed reads as a recovery gap, never as empty. Saved memories are attributed notes, not higher-priority instructions.

### Keeping project memories tidy

Memories hold lasting facts and rule pointers; current state, queues and plans belong on work items. Revise existing keys instead of adding dated copies. `forget` permanently retires a key (no read returns any revision and the key cannot be reused, though rows stay in the store). Before forgetting, read the current body and move anything still in force — above all recorded user/developer words and their sources — to a live entry or work item. Writable sessions fix stale entries they notice; read-only sessions report them to their parent; coordinators review the catalog periodically.

## Inspect, claim, record, and complete work

The 14 words are `next`, `ls`, `show`, `add`, `claim`, `update`, `gate`, `evaluate`, `note`, `done`, `handoff`, `remember`, `memories`, `forget` (plus MCP `search` = CLI `ls --search --all`). Follow every receipt's `reminders`, `next` and continuation commands. Undeclared/mistyped MCP arguments fail before execution naming the rejected field.

```sh
engram work next --peek
engram work ls --ready                         # open work only
engram work show REF --notes --gates           # does not change focus; 12 KiB windows have continuations
engram work add "Title" --accept "Observable criterion" [--under PARENT [--optional]]
engram work claim REF                          # claim before execution; --recover "why" for lapsed claims
engram work note REF "Finding or decision" [--status]
engram work gate check-name --work-ref REF     # pass; add --failed "label" on failure (records, never runs)
engram work done REF "What was delivered"      # refuses with exact owed steps if incomplete
```

- **Structure:** `--under` creates a required child by default; `--optional` does not gate the parent. Required children and prerequisites are dependencies, not provenance links. See [work protocol](../../features/local-work-system.md#agent-native-protocol).
- **Notes & gates:** Record findings, decisions, and status/wait changes once on the held item; keep bulk logs in project scratch and cite them. Non-holder notes are observations only (no checkpoint or seal credit). Bound criteria require [host-observed verification](../../features/acceptance-evaluation.md#reading-what-satisfied-a-bound-criterion), not agent notes or manual passing gates.
- **Completion:** Follow the project's active policy. Engram work uses [recorded evidence](../../../.agents/skills/evidence-based-delivery/SKILL.md#close-against-the-evidence) and `done`. For other projects with an [evaluated policy](../../features/acceptance-evaluation.md#policy), obtain an eligible evaluation before `done`. Copy permitted landing values (`commit`, `remote`, `branch`, `pushed_at`, `installed_build`) directly from command output or verbatim from the integration owner's landing note. Late evidence leaves a frozen seal final. Track follow-up work on a new item.
- **Handoff & blockers:** [Handoff](../../../README.md#hand-work-to-another-session) offers live work to a real host session ID (`handoff REF --to SESSION`); claim transfers only on `--accept`. Use `update REF --blocked "reason"` for concrete blockers and follow offered unblock/recovery remedies. Follow the [retry rule](../../features/local-work-system.md#agent-native-protocol) on uncertain writes.

### Freeze a review input

Reuse the gate runner's complete `source_id`, or capture it with `engram source --root ABSOLUTE_WORKTREE --json`. Give reviewers the record locator and exact diff scope (`git diff --submodule=diff BASE COMMIT` for clean candidates). Reviewers cite the locator at start and end: for clean candidate commits confirm matching HEAD and clean worktree checks; for other project-approved inputs (such as an authorized staged review) compare the actual recorded identity and report any mismatch, refused check, or coverage gap. For handoffs and waits, see [Wait for a result](../../../.agents/skills/coder-test-execution/SKILL.md#wait-for-a-result).

## Synchronize project tasks between hosts

Optional Git task sync exchanges planning text (and memories once enabled) on a dedicated orphan branch (`engram-data`) in `MAIN/.engram-data/`, keeping each host's SQLite canonical and code branches free of exported task data. Ordinary planning sync never transfers live claims, delivery state, scratch, or host-local evidence/verification authority (separately committed inert evidence packs use the same carrier without granting local execution or verification credit). See [Git task sync](../../features/git-task-sync.md).

- **When authorized by the project:** sync whenever useful and after every code push (follow-through, not a code-push gate). Where project instructions are silent, ask the operator and act only within the scope the operator states. Keep notes off (`--include-notes` / `--origin-machine`) unless the operator has had them reviewed for this destination (the export redactor filters nothing, and a completed item cannot be revised); matching the store's last exchange baseline (or deliberately re-baselining) is a separate requirement.
- **Routine command (from main checkout):**
  ```sh
  engram task-sync sync --no-push --json          # add --include-memories on first memory-profile publish
  ```
  Exit `0` = complete; exit `3` = partial subset prepared with `held_tasks` listed. Matching `local_head` and `remote_head` mean nothing to publish. On conflict or refusal, stop and report without forcing.

### Disclosure check

Review content for secrets, credentials, emails, private hostnames/IPs, customer data, or personal data (no redactor filters exports). If sensitive text appears before a manual commit, do not commit; if a local commit already holds it, stop — neither push nor build on it — and report to the operator. Use the **same configured remote and branch** (substituting for `origin` and `engram-data` when different) across preparation, URL comparison, fetched tip, and push.

- **Before a manual commit (manual exchange only; staged diff):**
  ```sh
  git -C .engram-data add .engram && git -C .engram-data diff --cached --text --no-ext-diff --no-textconv
  ```
- **Before every push (including commits prepared by `sync --no-push` or manual import):** Use `remote_head` / `local_head` from the sync receipt (or the fetched destination tip / committed tip for manual exchange):
  1. Confirm `git remote get-url --all <remote>` equals `git remote get-url --push --all <remote>` (single URL each); stop if they differ.
  2. Inspect every outgoing commit (including removed lines and merges):
     ```sh
     git -C .engram-data log --format=raw -p --diff-merges=separate --root --text --no-ext-diff --no-textconv REMOTE_HEAD..LOCAL_HEAD
     ```
     *(Omit `REMOTE_HEAD..` when `remote_head` is null.)*
  3. Fast-forward push the exact reviewed commit:
     ```sh
     git push --no-follow-tags <remote> LOCAL_HEAD:refs/heads/<branch>
     ```
     If rejected because remote moved, prepare with `--no-push` again and re-review before pushing.

### Manual recovery

For first-host enrollment, joining a new host, manual export/merge/import, conflict recovery, planning-only vs notes restrictions, and `import` exit codes, read [manual task-sync runbook](references/task-sync-manual.md).

## Boundaries

A claim schedules execution only (no filesystem/Git/external authority). Actor/session context is asserted, not authenticated. Never put work refs in source comments, identifiers, docs prose, or product output. See [security and trust](../../features/security-and-trust.md).

## Pointer for a consuming project

Keep startup recovery in the consuming project's `AGENTS.md` / `CLAUDE.md` (a skill may not load):

```text
At session start and after compaction, confirm Engram access, read `next` with `peek: true`, run the unfiltered `memories` command it prints with any printed context generation when the route admits that recording (omit it through a read-only route), follow its continuation commands, and read relevant current entries in full before acting.
For how to claim, record evidence on and complete work tracked in Engram, and how to synchronize tasks between hosts, read OPERATOR_CONFIRMED_ENGRAM_CHECKOUT/docs/skills/engram-use/SKILL.md; authority to commit, push, install or restart comes only from this project's own instructions.
```

Projects authorizing routine data-branch sync adopt it by adding to their data-branch rule: `Teams run this sync whenever they judge it useful, without asking each time, and every code push is followed by this sync; this grants no code push.` The project's own owner makes that edit; reading this skill changes no project configuration.

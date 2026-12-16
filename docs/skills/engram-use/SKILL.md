---
name: engram-use
description: Use Engram to track, inspect, claim, record evidence on, complete or recover work in any project. Covers operator onboarding, agent recovery, the work protocol and Git task sync between hosts; use a project's contributor skill when changing Engram itself.
---

# Using Engram in a project

Authority to commit, push, install or restart comes only from the consuming project's own instructions, never from this skill. Never write secrets, credentials, tokens, customer data, or private personal data into Engram — cite a file path or vault reference instead (revising or forgetting does not erase history, backups, or exports; rotate any exposed secret).

## Operator onboarding

Only run setup when requested by the operator; report a missing store, home or project binding rather than guessing or initializing one. See [build and setup](https://github.com/grlap/Engram/blob/master/README.md#build-and-set-up) and [host checklist](https://github.com/grlap/Engram/blob/master/docs/host-checklist.md#base-tier).

1. Verify the operator-provided installation with `engram --version`. For a source installation, the operator runs `cargo +stable install --path . --locked` from the Engram checkout.
2. Track one `.engram-project` at the project root with a stable project id shared across all worktrees. Without `--project-file`, Engram walks up to the nearest `.engram-project` (not stopping at `.git`); invalid/unreadable markers fail closed, and never fix a missing-marker refusal by creating a second `.engram-project` in a subdirectory.
3. Supply an absolute, local, non-synced store home via `--home` or `ENGRAM_HOME` (no default exists).
4. Supply `ENGRAM_ACTOR_ID` and a distinct persistent `ENGRAM_SESSION_ID` per concurrent logical session (reuse that session's ID on resume, never reuse another session's ID, and never invent `local-process-` IDs).
5. Operator runs `engram init`, then `engram doctor`, and configures host integration and `engram mcp` with the same home, project binding, and identity as the shell. Use injected MCP tools first; otherwise `engram --home <abs-home> work ...`.

## Recover at session start and after compaction

Follow [recovering saved guidance](https://github.com/grlap/Engram/blob/master/docs/host-checklist.md#recover-saved-guidance-after-compaction):
1. Call `next` with `peek: true` (`engram work next --peek`) — non-advancing orientation; never use ordinary `next` in a recovery hook.
2. Run the unfiltered `memories` command it prints (pass any printed `context_generation` when the route admits recording; omit it on a [read-only child](https://github.com/grlap/Engram/blob/master/docs/features/cli-and-mcp.md#read-only-mode)), follow continuation pages, and read relevant current entries in full (`memories KEY --full`), even when `changed: false`.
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

- **Structure:** `--under` creates a required child by default; `--optional` does not gate the parent. Required children and prerequisites are dependencies, not provenance links. See [work protocol](https://github.com/grlap/Engram/blob/master/docs/features/local-work-system.md#agent-native-protocol).
- **Notes & gates:** Record findings, decisions, and status/wait changes once on the held item; keep bulk logs in project scratch and cite them. Non-holder notes are observations only (no checkpoint or seal credit). Bound criteria require [host-observed verification](https://github.com/grlap/Engram/blob/master/docs/features/acceptance-evaluation.md#reading-what-satisfied-a-bound-criterion), not agent notes or manual passing gates.
- **Completion:** Use recorded evidence and follow your project's [active acceptance policy](https://github.com/grlap/Engram/blob/master/docs/features/acceptance-evaluation.md#policy). Obtain the eligible evaluation required by that policy before `done`. Copy permitted landing values (`commit`, `remote`, `branch`, `pushed_at`, `installed_build`) directly from command output or verbatim from the integration owner's landing note. Late evidence leaves a frozen seal final. Track follow-up work on a new item.
- **Handoff & blockers:** [Handoff](https://github.com/grlap/Engram/blob/master/README.md#hand-work-to-another-session) offers live work to a real host session ID (`handoff REF --to SESSION`); claim transfers only on `--accept`. Use `update REF --blocked "reason"` for concrete blockers and follow offered unblock/recovery remedies. Follow the [retry rule](https://github.com/grlap/Engram/blob/master/docs/features/local-work-system.md#agent-native-protocol) on uncertain writes.

### Freeze a review input

Reuse the gate runner's complete `source_id`, or capture it with `engram source --root ABSOLUTE_WORKTREE --json`. Give reviewers the record locator and exact diff scope (`git diff --submodule=diff BASE COMMIT` for clean candidates). Reviewers cite the locator at start and end: for clean candidate commits confirm matching HEAD and clean worktree checks; for other project-approved inputs (such as an authorized staged review) compare the actual recorded identity and report any mismatch, refused check, or coverage gap.

## Synchronize project tasks between hosts

Optional Git task sync exchanges planning text (and memories once enabled) on a dedicated orphan branch (`engram-data`), keeping each host's SQLite canonical and code branches free of exported task data. The manual route uses `MAIN/.engram-data/`. Ordinary planning sync never transfers live claims, delivery state, scratch, or host-local evidence/verification authority (separately committed inert evidence packs use the same carrier without granting local execution or verification credit). See [Git task sync](https://github.com/grlap/Engram/blob/master/docs/features/git-task-sync.md).

When retrying `sync` after a conflict, hold or refusal, keep the original destination and profile and always include `--no-push`, even if the original command could push. Use the new receipt for the [disclosure check](#disclosure-check) before any separately authorized fast-forward push.

- Follow the consuming project's authority and sync schedule. Where those instructions are silent, ask the operator for the scope. Keep `--include-notes` and `--origin-machine` off unless the operator has had the content reviewed for the destination. Match the store's last exchange baseline unless deliberately re-baselining.
- **Routine command (from main checkout):**
  ```sh
  engram task-sync sync --no-push --json          # add --include-memories on first memory-profile publish
  ```
  Exit `0` means complete. Exit `3` reports a partial subset with `held_tasks` listed. Matching `local_head` and `remote_head` mean nothing to publish.
- If sync reports a Git conflict, the authorized agent records the refusal, exact `conflict_id` and original options, compares the base, local and incoming versions, and [resolves the conflict](references/task-sync-manual.md#resolve-an-ordinary-sync-conflict). Keep both histories, validate the result, and resume with the original destination and profile in prepare-only mode (`--no-push`). For a hold, refused or partial import, or conflicting SQLite planning, follow the [reported recovery path](references/task-sync-manual.md#handle-holds-and-import-refusals).

### Disclosure check

Review content for secrets, credentials, emails, private hostnames/IPs, customer data, or personal data (no redactor filters exports). If sensitive text appears before a manual commit, do not commit; if a local commit already holds it, stop — neither push nor build on it — and report to the operator. Use the **same configured remote and branch** (substituting for `origin` and `engram-data` when different) across preparation, URL comparison, fetched tip, and push. Run remote operations from the main checkout, including branch checks and fetches for manual exchange. A relative filesystem remote is interpreted from that checkout.

- **Before a manual commit (manual exchange only; staged diff):** Review the prepared index. Leave separate working-tree edits unstaged.
  ```sh
  git -C .engram-data diff --cached --text --no-ext-diff --no-textconv
  ```
- **Before every push (including commits prepared by `sync --no-push` or manual import):** Run these commands from the main checkout. Substitute the full commit IDs for `REMOTE_HEAD` and `LOCAL_HEAD`. For ordinary sync, take them from the receipt's `remote_head` and `local_head`. For manual exchange, use the verified destination commit as `REMOTE_HEAD` and the reviewed import commit from the data checkout as `LOCAL_HEAD`, as recorded in the runbook. For a confirmed absent destination branch, use null `REMOTE_HEAD`.
  1. Confirm `git remote get-url --all <remote>` equals `git remote get-url --push --all <remote>` (single URL each); stop if they differ. Resolve a local filesystem path to its absolute destination from the main checkout. For manual exchange, verify that the resulting destination and branch match the recorded source of `REMOTE_HEAD`, or the destination and branch checked as absent for a first publication.
  2. Inspect every outgoing commit (including removed lines and merges):
     ```sh
     git log --format=raw -p --diff-merges=separate --root --text --no-ext-diff --no-textconv REMOTE_HEAD..LOCAL_HEAD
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

A claim schedules execution only (no filesystem/Git/external authority). Actor/session context is asserted, not authenticated. Never put work refs in source comments, identifiers, docs prose, or product output. See [security and trust](https://github.com/grlap/Engram/blob/master/docs/features/security-and-trust.md).

## Pointer for a consuming project

The consuming project's owner or authorized operator performs the setup below. Reading this skill changes no project configuration.

Choose a published [Engram revision](https://github.com/grlap/Engram/commits/master/) and record its commit ID. From that revision's source archive, copy the entire `docs/skills/engram-use/` directory into the consuming project, including `references/` alongside `SKILL.md`. Register that directory with the host's skill loader or point to its local `SKILL.md` from the project's agent instructions. Agents use the local copy with the installed Engram CLI or MCP tools. To open matching upstream documentation, replace `master` in a documentation link with the recorded commit ID.

Keep startup recovery in the consuming project's `AGENTS.md` / `CLAUDE.md` (a skill may not load). Replace `PROJECT_SKILL_PATH` with the copied directory's path:

```text
At session start and after compaction, confirm Engram access, read `next` with `peek: true`, run the unfiltered `memories` command it prints with any printed context generation when the route admits that recording (omit it through a read-only route), follow its continuation commands, and read relevant current entries in full before acting.
For work tracking and task sync, read PROJECT_SKILL_PATH/SKILL.md. Authority to commit, push, install or restart comes only from this project's own instructions.
```

The consuming project's owner sets who may run task sync, the destination, the export profile, when to sync and who may publish the data branch in the project's own instructions.

# Manual Git Task-Sync Runbook

Use this reference only for first-host setup, joining a new host, manual export/import previews, or resolving sync conflicts/refusals. For routine sync, use `engram task-sync sync --no-push --json` and the [disclosure check](../SKILL.md#disclosure-check).

## What is exchanged and planning-only exports

- **Exchanged:** task planning (title, outcome, acceptance, kind, priority, labels, assignment, parent, prerequisites, blockers, reported lifecycle) plus project memories once `--include-memories` enables `memory_profile` in `.engram/project.json`. Imported completions are reported outcomes only (no local seal, acceptance pass, or verification credit).
- **Not exchanged:** live claims, runs, sessions, grants, delivery state, host-local evidence/verification authority, private scratch.
- **Use planning-only exports:** Keep `--origin-machine` and `--include-notes` off unless the operator has had them reviewed for this destination (the export redactor filters nothing, and a completed item cannot be revised). On a task both stores already hold, additive immutable notes, new episodes, and strictly higher activity revisions are accepted, while rewriting, removing, or rolling back notes/activity causes `import` to refuse that task (`unsupported_fields`, exit `3`). Separately, every export must match the store's last exchange baseline's note selection unless deliberately re-baselining.

## Keep the exchange state (manual route)

Keep two private records outside `.engram-data/` in project scratch:
- **Basis:** byte-for-byte file copy (`cp` / `Copy-Item`, never PowerShell `>` redirect which writes UTF-16) of `.engram-data/.engram/project.json` right after this host's own export changed it. Needed for `--rebuild --basis` enrollment/recovery.
- **Imported commit:** latest data-branch commit whose `import` exited `0` on this host (`local_head` from last successful `sync`).

Before any manual refresh, exchange, or push, verify all three:
1. `git -C .engram-data rev-parse HEAD` equals the recorded imported commit (unless branch is unborn). If `HEAD` differs (interrupted run, exit `1`, or exit `3`), never export, commit, or push on top of it (that would silently revert the other host's tasks). Keep that commit and the old basis; rerun the same `import` only if the refusal was transient (lock/I/O), otherwise stop and report to the operator.
2. `git -C .engram-data rev-parse -q --verify MERGE_HEAD` prints nothing (if a merge is open, run `git -C .engram-data merge --abort` and stop).
3. `git -C .engram-data status --porcelain` prints nothing (if dirty, stop and report its status).

## Publish from the first host

Run from the main checkout with confirmed Engram context (`--home` / `.engram-project`), substituting the project's configured `<remote>` and `<branch>` (defaults `origin` / `engram-data`) throughout — pass `--branch <branch>` to every explicit `export`/`import` (and `--remote <remote> --branch <branch>` to routine `sync`) when overriding the defaults:

1. Opt in quoting the user's request: `engram task-sync enable --user-instruction "<request>"` (MCP: `task_sync_settings` `action: enable`).
2. Ensure `/.engram-data/` is ignored (`.gitignore` or `.git/info/exclude`).
3. Run `engram task-sync data-init --branch <branch>` (creates locked data worktree; leave in place during cleanup). If `<remote>` already has `<branch>`, follow [Join a new host](#join-a-new-host) instead.
4. Export: `engram task-sync export .engram-data/.engram --branch <branch> --json` (add `--include-memories` if exchanging memories) and copy the basis file.
5. Run the **pre-commit staged disclosure check** (`git -C .engram-data add .engram && git -C .engram-data diff --cached --text --no-ext-diff --no-textconv`), then commit only `.engram/` in `.engram-data`.
6. Enroll by importing the committed folder (carry `--include-memories` if the branch carries memories):
   `engram task-sync import .engram-data/.engram --branch <branch> --rebuild --basis <private>/basis.json --json [--include-memories]`. Record the commit as imported only on exit `0`; on any non-zero exit stop and keep the commit and prior basis.
7. Only after exit `0`, run the **post-import push disclosure check** in [engram-use](../SKILL.md#disclosure-check) (using `<remote>`, `<branch>`, committed tip `LOCAL_HEAD`, and null `REMOTE_HEAD`) and fast-forward push as project rules allow.

## Join a new host

Requires an empty destination store (after `engram init`), run from the main checkout with confirmed Engram context (`--home` / `.engram-project`) and the project's configured `<remote>` and `<branch>` (defaults `origin` / `engram-data`) throughout (pass `--branch <branch>` to every explicit `import`/`export` when overriding the default):
1. Run `engram task-sync enable --user-instruction "<request>"` and `engram task-sync data-init --branch <branch>`.
2. Fetch and fast-forward into the unborn branch:
   `git -C .engram-data fetch <remote> <branch> && git -C .engram-data merge --ff-only FETCH_HEAD`.
3. Dry-run: `engram task-sync import .engram-data/.engram --branch <branch> --empty-basis --dry-run --json` (add `--include-memories` if branch holds memories, here and on every later explicit import). Continue only on exit `0`; otherwise stop and report.
4. Run without `--dry-run`; on exit `0` record `HEAD` as imported commit and run `engram readiness`.

## Manual refresh, bidirectional exchange, and recovery

Never delete `.engram-data/.engram` before exporting; export updates files in place. Run when no other local session is mutating tasks (concurrent edits trigger `task_sync_divergent_planning`). Add `--include-memories` to every explicit `export` and `import` whenever the branch holds memories, and pass `--branch <branch>` on every explicit `export`/`import` (and `--remote <remote> --branch <branch>` on routine `sync`) when substituting the project's configured `<remote>` and `<branch>` for `origin` and `engram-data`. After resolving an incomplete `sync` import or Git conflict, rerun the original `sync` command with the same options.

1. Pass the three state checks above.
2. **Refresh export:** run `engram task-sync export .engram-data/.engram --branch <branch> --json [--include-memories]`. On failure, restore with `git -C .engram-data restore --source=HEAD --staged --worktree -- .engram`, run `git -C .engram-data status`, stop and report the refusal and any untracked files left behind without deleting them. Copy new basis if `.engram/project.json` changed. Stage `.engram` and check `git -C .engram-data diff --cached --name-status`: it may list **only** `.engram/project.json`, `.engram/tasks/*`, and (with `--include-memories`) `.engram/memories/*`; if anything else appears, restore as above and stop. If empty, skip commit. Otherwise run the **pre-commit staged disclosure check**, commit, and run `engram task-sync import .engram-data/.engram --branch <branch> --json [--include-memories]` (record new `HEAD` only on exit `0`; otherwise stop and keep commit + old basis).
3. **Fetch & merge:** `git -C .engram-data fetch <remote> <branch>` (use `FETCH_HEAD` as `REMOTE_HEAD` for step 6).
   - If `FETCH_HEAD` is **already an ancestor** of `HEAD` (`git -C .engram-data merge-base --is-ancestor FETCH_HEAD HEAD`), go directly to step 6.
   - Otherwise run `git -C .engram-data merge --no-commit FETCH_HEAD`:
     - **Fast-forward** (no merge commit open — `git -C .engram-data rev-parse -q --verify MERGE_HEAD` prints nothing): no commit needed; proceed to step 4.
     - **True merge** (`MERGE_HEAD` exists): resolve conflicts (keep independent edits from both sides; for memory conflicts preserve fetched revision files/tombstones and see [project memory exchange](../../../features/git-task-sync.md#project-memory-text-exchange)), run the **pre-commit staged disclosure check**, and run `git -C .engram-data commit --no-edit`. On any failure or sensitive text before commit, run `git -C .engram-data merge --abort` and stop.
4. **Check for task removals:** `git -C .engram-data diff --no-renames --name-status --diff-filter=D <imported commit> HEAD -- .engram/tasks` must list nothing **unless the operator has stated that removal is intended** (a missing task file irreversibly cancels the task and retires its ID on import). Otherwise stop and keep the commit.
5. **Import:** run `engram task-sync import .engram-data/.engram --branch <branch> --dry-run --json [--include-memories]` (`--rebuild --basis <private>/basis.json` only for full rebuild). Continue only on exit `0`; on any non-zero exit stop, keep the commit and old basis, and report. Run the same import without `--dry-run`; record `HEAD` as imported commit only on exit `0` (otherwise keep commit and old basis).
6. **Push (only after successful import):** run the **post-import push disclosure check** in [engram-use](../SKILL.md#disclosure-check) using fetched destination tip `REMOTE_HEAD` and committed `LOCAL_HEAD` (`HEAD`), then fast-forward push. If rejected because remote moved, restart from step 1 (never force).

### `import` exit codes

- `0`: all changes applied.
- `1`: whole import refused (nothing written) or I/O/storage error; see [refusal codes](../../../features/task-planning-text.md#refusal-codes).
- `2`: usage error.
- `3`: partial apply — independent tasks applied while held/refused tasks (`unsupported_fields`, live claim) were skipped. Keep the incoming commit and prior basis; do not overwrite it with a fresh export.

Note: a fetch or push never proves the remote host imported anything. On Windows with CRLF conversion, check `git -C .engram-data status` after exporting.

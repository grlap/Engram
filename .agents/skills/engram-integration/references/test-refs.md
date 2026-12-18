# Remote test refs and task-sync data branch

Narrow Git push exceptions complementing [landing authority](landing-authority.md#authority-and-git). None covers rebase, force-push, history rewrite, `master`, or any branch or remote other than the one that exception names.

## Test refs for remote runs

The Merger (integration owner) may push a **merge-ready** detached candidate commit (every required review complete with no outstanding Medium-or-higher finding and no deferred in-scope Medium, focused compile/tests passed, parent = current `master`, ordinary commit message) to `origin` as `<commit>:refs/heads/test/<item>-<commit8>`:
1. Record complete `source_id` on the item before pushing (must equal reviewed or cleanly carried `source_id`).
2. Runner checks it out in a fresh clean worktree, runs the standard launcher, and pushes nothing back.
3. Focused run = evidence only; full gate counts as the landing gate on any host when the launcher observes that same recorded `source_id` at admission, before, and after execution, and the **run ID, host, and all three `source_id` observations are recorded on the item** (a missing or incomparable value does not count; Windows-only changes still need a Windows gate). Failed gate returns to owner.
4. Delete the ref once evidence is recorded (latest at item close) and record push + deletion (`commit`, `source_id`, timestamps) on the item. Never merge; this grants no other commit, push, install, or restart.

## Author test refs

The author of a candidate commit (parent already on `origin`, no review required first) may push `<commit>:refs/heads/author-test/<item>-<commit8>` to create a **new** ref (confirm absent on `origin` first; never update an existing ref, never merge). Because `origin` is public, confirm the **whole candidate is safe to publish and carries no secret** before pushing. Runner fetches into a clean worktree matching that exact commit; runs carry bundle-equivalent weight (no extra landing weight). Author deletes only that ref with an explicit refspec once requested runs are recorded (latest at item close) and records push + deletion on the item. This grants no other commit, push, install, or restart.

## S3 pilot folder exchange

Temporary two-host pilot exception (private Windows→Mac SSH bare repo, never `origin`): see [S3 pilot rules](s3-pilot.md).

## Task-sync data branch

Run `engram sync` for an enrolled project. Git uses the project's configured remote. Routine sync may commit task and memory exports and push `engram-data` by fast-forward to the same project repository. Any session may run routine sync within this scope. Sync whenever useful and after each code push. No separate approval or preflight is required for a Git remote name, transport or checkout path. Never force-push, rebase or rewrite history. This permission covers only project data on `engram-data` and grants no other commit, push, install or restart.

Follow [engram-use](../../../../docs/skills/engram-use/SKILL.md#synchronize-project-tasks-between-hosts). Its privacy warning applies when authors write tasks and project memories. Saving, preparing, syncing and retrying require no content inspection or attestation by a person, model or scanner. Ordinary sync automatically applies compatible changes, including committed task deletions and project memory tombstones. The configured profile, structural and import checks, and any active operational stop still apply. Keep exchanged data out of agent context, except for the one reported task conflict being resolved, and report only status, counts and identifiers. Follow the [manual push procedure](../../../../docs/skills/engram-use/SKILL.md#verify-a-manual-push-destination) only for a separately authorized manual exchange.

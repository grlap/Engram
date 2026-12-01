# Remote test refs and task-sync data branch

These narrow Git push exceptions complement [landing authority](landing-authority.md). None covers a rebase, force-push or history rewrite.

## Test refs for remote runs

As an exception to the commit/push rule in [landing authority](landing-authority.md), the Merger (integration owner) may push a merge-ready candidate commit to origin as `refs/heads/test/<item>-<commit8>` (the item's short work ref and the first eight hex digits of the commit id), so that a remote runner tests exactly that commit:

- Merge-ready means every required review is complete with no outstanding
  Medium-or-higher finding, and a focused compile and tests covering the
  change have passed on that commit.
- The commit is detached, on no local branch, with the master commit it
  was prepared on as its parent and an ordinary commit message.
- Before pushing, the integration owner records the commit's complete
  `source_id` on the item. It is the only identity of the input. It must
  equal the reviewed candidate's recorded `source_id`, or, after a clean
  carry under `/review-changes` section 6a, the carried candidate's recorded
  `source_id`.
- Push only that commit, only with the refspec
  `<commit>:refs/heads/test/<item>-<commit8>`; never master, another branch
  or remote, a force-push, rebase or merge.
- The runner checks the commit out in a fresh, clean worktree, runs the
  standard launcher and pushes nothing back.
- A focused run is evidence only. A full gate counts as the landing gate
  for that commit on any host, with equal weight, when the launcher
  observes that same `source_id` at admission, before and after execution
  and the run id, host and those values are recorded on the item. A
  missing or incomparable value does not count. A change to Windows-only
  code or tests also needs a Windows gate.
- A failed gate returns the input to its
  owner. Landing follows the standing approval, including installing the
  binary built from that commit.
- Delete the ref once its evidence is recorded, and at the latest when the
  item closes. Record the push and the deletion (commit id, `source_id`,
  times) on the item. This grants no other commit, push, install or
  restart.

## Author test refs

So that remote runners test the exact commit at any stage, the session that wrote a candidate commit may, as a further exception, push exactly that commit to origin as `refs/heads/author-test/<item>-<commit8>`, where `<item>` is the item's short work ref and `<commit8>` is the first eight hex digits of the commit id, with the explicit refspec `<commit>:refs/heads/author-test/<item>-<commit8>`: never master or another branch, another remote, a force-push, rebase or merge. The push only creates that ref: the pusher first confirms it is absent on origin and never updates an existing ref. The candidate's parent must already be on origin, so that the push publishes no other commit. No review is needed first. The repository is public and a pushed ref is visible to anyone, so before pushing, the pusher confirms the whole candidate is safe to publish and carries no secret. The runner fetches the ref into its own clone, checks the commit out in a fresh worktree whose index and tracked files equal that commit and which holds no untracked files, and confirms that the commit it ran is the one the request names. A run on such a ref counts exactly as the same run from a bundle of that commit would, and gains no landing weight that such a bundle run lacks; the landing rules are unchanged. The pusher deletes only that same ref, with an explicit refspec, once the evidence of every run requested on that ref is recorded, and at the latest when the item closes, and records the push and the deletion (commit id, times) on the item. This grants no other commit, push, install or restart.

## S3 pilot folder exchange

S3 pilot folder exchange, through a private bare repository over the existing Windows↔Mac SSH path, never origin. As an exception to the commit/push rule in [landing authority](landing-authority.md#authority-and-git) and the no-remote-shell rule in `AGENTS.md`, for the two-host Git-folder sync pilot only, an agent assigned as a pilot host's lane by the pilot item may run Git in exactly these ways. It may create the private bare repository `target/s3-pilot/folder.git` in the Mac's Engram checkout and one pilot clone of it under `target/s3-pilot/` on each host; a pilot clone has that bare repository as its only remote. It may export task data from that host's fresh pilot store (`target/s3-pilot/home-a` on Windows, `target/s3-pilot/home-b` on the Mac; never an operational store) into its pilot clone's `.engram/` folder, and commit there only `.engram/project.json` and files under `.engram/tasks/`. The Windows pilot clone may fetch from and push to that bare repository only over the existing Windows→Mac SSH path, with strict host-key checking, as user greg; the Mac pilot clone uses it as a local path. A push is only a fast-forward of the bare repository's single branch `pilot`, never `--force`, `--force-with-lease` or a `+` refspec. A diverged history is resolved by fetching, writing the agent-merged folder on top of the fetched head and committing that as a new fast-forward commit. Never origin, master, any other branch or remote, or any code, documentation or other file outside those task files; never a force-push, rebase or merge. Each commit and push is recorded on the pilot item (host, commit id, tree id, time). The bare repository and pilot clones are removed when the pilot item closes. This grants no other commit, push, install or restart.

## Task-sync data branch

An agent session may commit task and memory exports in the project's dedicated data worktree (`MAIN/.engram-data/`) to the orphan branch `engram-data` and push that branch to origin as a routine sync step. Only that branch, fast-forward only (fetch, agent merge, commit, push); never force-push, rebase or history rewrite, never master or another branch, never code, docs or tests. The origin repository may be public, so every pushed export is visible to anyone: before each push the pusher confirms the export carries no secret, credential or private personal data. This grants no other commit, push, install or restart. Teams run this sync whenever they judge it useful, without asking each time, and every code push is followed by this sync; this grants no code push.

For the sync procedure and disclosure check, follow [engram-use](../../../../docs/skills/engram-use/SKILL.md#synchronize-project-tasks-between-hosts).

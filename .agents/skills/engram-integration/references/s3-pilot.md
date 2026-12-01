# S3 Pilot Folder Exchange (Temporary Exception)

As an exception to the commit/push rule in [landing authority](landing-authority.md#authority-and-git) and the no-remote-shell rule in `AGENTS.md`, for the two-host Git-folder sync pilot only, an agent assigned as a pilot host's lane by the pilot item may run Git in exactly these ways:

- Create private bare repo `target/s3-pilot/folder.git` in the Mac Engram checkout and one pilot clone under `target/s3-pilot/` on each host (with that bare repo as its only remote).
- Export task data from that host's fresh pilot store (`target/s3-pilot/home-a` on Windows, `target/s3-pilot/home-b` on Mac — never an operational store) into the pilot clone's `.engram/` folder, committing only `.engram/project.json` and `.engram/tasks/`.
- Windows pilot clone fetches/pushes over the existing Windows→Mac SSH path with strict host-key checking as user `greg`; Mac pilot clone uses the local path.
- Fast-forward pushes only to branch `pilot` (never `--force`, `--force-with-lease`, `+` refspec, `origin`, `master`, other branches/remotes, or non-task files; never a force-push, rebase, or merge; resolve divergence by fetching, writing the agent-merged folder on top of fetched head, and committing fast-forward).
- Record each commit and push on the pilot item (host, commit ID, tree ID, time). Remove the bare repo and pilot clones when the pilot item closes. Grants no other commit, push, install, or restart authority.

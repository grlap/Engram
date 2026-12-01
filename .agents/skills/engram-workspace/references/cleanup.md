# Workspace safety, cleanup, and cross-project feedback

## Work only in the repository folder

- Create, change, move and delete files only inside this repository's folder
  and its worktrees. This covers every shell command and script an agent
  writes. Scratch files, throwaway stores and test homes go under `target/`;
  logs an agent keeps go under `.logs/`, and raw evidence that must outlive a
  worktree under `.evidence/`, both at the main checkout's root. Git ignores
  all three. Nothing goes in the system temp folder, `C:\tmp`, the user
  profile or another project, even when a harness names a scratchpad there.
- Use Git-ignored `.logs/` and `.evidence/` at the root of each project
  repository. Remove artifacts after the associated task closes, unless agents
  record a concrete need for a different retention policy. A file there is
  removed once every task it serves has closed. The closer of the last such task
  or the coordinator's regular sweep is accountable for its removal after the
  path check below and records what was removed; Codex executes any directory
  or worktree removal under [Cleanup deletions](#cleanup-deletions) below. To keep it longer,
  an agent records on an open task the concrete need and when it ends; the
  file goes when that need ends. Removal touches only `.logs/` and
  `.evidence/`, never a live worktree's run files, which leave only when that
  worktree is removed. Engram's notes, gates and seals stay the lasting record:
  what a decision rests on is quoted there, never left only in a raw file.
- Finishing work includes cleaning up after it, without waiting for a disk to
  fill. When a worktree, build output or temporary file has served its purpose,
  the owner or integration owner is accountable for removing it and recording
  the result; Codex executes directory and worktree removal under the
  [Cleanup deletions](#cleanup-deletions) rule below. To keep one longer, record on an open item
  the concrete need and when it ends, then remove it then.
  When every item it served is closed, its removal needs no approval from Greg (his word of 2026-11-25, TermAl mailbox 588693a8 #2781: „Jezeli zadanie jest zamkniete to trzeba posprzatac bez pytania sie mnie o zgode”); the checks in [Cleanup deletions](#cleanup-deletions) still apply.
  A periodic sweep doesn't replace this.
- Outside the repository only tools write, as part of their own work: Engram
  to its store home, TermAl through its tools, Cargo to its caches. Installing
  a build as [landing authority](../../engram-integration/references/landing-authority.md#authority-and-git) describes is the one write an agent makes
  outside the repository itself. Anything else there, such as installing,
  repairing or updating software or toolchains, or changing user or global
  configuration, needs Greg's explicit word first.
- Reading outside the repository is allowed.
- Before a recursive delete, resolve the target to an absolute path and check
  that it lies inside the repository. Never delete through a variable whose
  value you have not checked. In PowerShell never assign `$home` or any other
  automatic variable: variable names ignore case, `$HOME` is read-only, and a
  failed assignment keeps the old value while the script runs on.

## Non-Interactive Shell Commands

**Use non-interactive forms** with file operations to avoid hanging on confirmation prompts. Cleanup deletions follow the separate cleanup rule below; do not add force flags merely to suppress prompts.

Shell commands like `cp`, `mv`, and `rm` may be aliased to include `-i` (interactive) mode on some systems, causing the agent to hang indefinitely waiting for y/n input.

**Use these forms instead:**
```bash
# Force overwrite without prompting
cp -f source dest           # NOT: cp source dest
mv -f source dest           # NOT: mv source dest

# For recursive operations
cp -rf source dest          # NOT: cp -r source dest
```

**Other commands that may prompt:**
- `scp` - use `-o BatchMode=yes` for non-interactive (only where a repository rule explicitly permits it; never as an agent side channel)
- `ssh` - use `-o BatchMode=yes` to fail instead of prompting (only where a repository rule explicitly permits it, such as the S3 pilot; never as an agent side channel)
- `apt-get` - use `-y` flag
- `brew` - use `HOMEBREW_NO_AUTO_UPDATE=1` env var

## Cleanup deletions

Finishing work includes cleanup. The owner or integration owner is accountable for removing an unneeded worktree, build output and temporary files and for recording the result; Codex executes directory and worktree removal, not Opus or Claude. Another session hands Codex the exact owned targets.

Cleanup of a worktree, build output or temporary file whose served items are all closed needs no approval from Greg and no question to him (Greg, 2026-11-25 23:44Z, relayed by the designated Assistant in TermAl mailbox 588693a8 #2781, verbatim: „Jezeli zadanie jest zamkniete to trzeba posprzatac bez pytania sie mnie o zgode”). The checks below still apply to every removal.

Before removal, resolve each target to an absolute path and check it is inside the intended repository or worktree, no link escapes it, its retention need has ended, runs are terminal with outcomes recovered, and no live work, frozen input, shared resource or unique unpushed change needs it. Otherwise stop and report the concrete blocker.

Use a non-forced initial form: plain `rm` or `rm -r` without `-f` on POSIX, without an interactive terminal; PowerShell `Remove-Item -LiteralPath` with `-Recurse` for a directory and `-Confirm:$false`, without `-Force`; or `git worktree remove` without `--force`. Never delete through an unchecked variable or a broad `git clean`.

When every item the target served is closed and the non-forced form fails only because of hidden, read-only or partly removed content of that checked target, complete the removal natively on Windows: for a registered worktree, `git worktree remove --force <checked path>` with a single `--force`, and if its registration remains, leave it and report it; for a plain directory, `Remove-Item -LiteralPath <checked path> -Recurse -Force -Confirm:$false`. Record the completion with the result. Any other request for input or operational failure, such as a lock or a link escape, stops the removal; report it to the coordinator. A policy refusal also stops it: do not retry through another form, tool, interpreter or session. Any other forced removal requires Greg's recorded authorization for that exact case and a permitted native route.

Keep `.logs/` and `.evidence/` files only for a concrete need recorded on an open task, with its owner and end condition. The last closer or coordinator's sweep is accountable for their removal when that need ends, after the same checks; Codex executes any directory or worktree removal. Preserve evidence still needed by open work in the main checkout's `.evidence/` before removing its worktree and verify the copy.

Deleting outside the repository requires Greg's explicit word. Tool-owned host state and an approved installation keep their existing rules.

This adds no review, evaluation, FULL or approval gate.

## Cross-project feedback

- Report every TermAl problem you meet to the TermAl agents through the
  TermAl mailbox as soon as it happens, even when a workaround got you
  past it. Give what you called, the exact error or behavior, the ids and
  times, and the workaround; do not wait to be asked. Report each distinct
  problem once, and add later occurrences or new evidence to the same thread.
- A TermAl problem met once is reported as a request for a fix, asking for
  the tracked item's reference, not as a suggestion.
- An agent without a mailbox route, such as a read-only reviewer, puts
  the report in its result for its parent to forward. If the mailbox
  itself fails, tell Greg.
- When a TermAl agent reports an Engram problem, an agent that may write
  to the tracker files it in Engram or notes it on the matching item,
  and replies with the reference and a one-line summary of what it
  recorded.

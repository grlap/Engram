# Workspace safety, cleanup, and cross-project feedback

## Work only in the repository folder

- Create, edit, move, and delete files **only inside this repository and its worktrees** (including all agent scripts).
  - Scratch / throwaway stores: `target/`
  - Retained logs: `.logs/` (main checkout root)
  - Evidence outliving a worktree: `.evidence/` (main checkout root; see [evidence archival](evidence-archive.md))
  - Never write to system temp, `C:\tmp`, the user profile, or another project.
- **Outside writes:** Only tools write outside the repo (Engram store home, TermAl host state, Cargo caches), plus an approved binary install under [landing authority](../../engram-integration/references/landing-authority.md#authority-and-git). Software/toolchain/global-config changes require Greg's explicit word. Reading outside the repo is allowed.
- **Main-checkout protection:** Never run any `git clean` in the main checkout that removes ignored files (`-x` or `-X`, with `-d` or any pathspec reaching `.evidence/` or `.logs/`).
- **PowerShell guard:** Never assign `$home` or another automatic variable (case-insensitive, `$HOME` is read-only; failed assignment leaves the old value intact).

## Non-Interactive Shell Commands

Use non-interactive flags for routine overwrites (`cp -f`, `mv -f`, `cp -rf`, `apt-get -y`, `HOMEBREW_NO_AUTO_UPDATE=1`) so commands never hang on y/n prompts. Only use `ssh`/`scp -o BatchMode=yes` where a repository rule explicitly permits them (e.g., [S3 pilot](../../engram-integration/references/test-refs.md#s3-pilot-folder-exchange)); never as an agent side channel. Do not add force flags to cleanup deletions merely to suppress prompts.

## Cleanup deletions

- **Accountability & executor:** Finishing work includes cleaning up unneeded worktrees, build outputs, and `.logs/`/`.evidence/` artifacts once every served item is closed (no Greg approval needed — Greg, 2026-11-25 23:44Z, relayed in TermAl mailbox 588693a8 #2781: *„Jezeli zadanie jest zamkniete to trzeba posprzatac bez pytania sie mnie o zgode”*). The owner / closer / integration owner is accountable and records the result; **Codex executes directory and worktree removal** (not Opus/Claude; hand Codex exact owned targets). To retain an artifact longer, record the concrete need and end condition on an open task.
- **Mandatory pre-delete checks:** Resolve each target to an absolute path and verify: (1) inside the intended repo/worktree, (2) no symlink/junction escapes it, (3) retention need has ended (see [evidence archival](evidence-archive.md) for worktrees), (4) all runs are terminal with outcomes recovered, (5) no live work, frozen input, shared resource, or unique unpushed change depends on it. Never delete through an unchecked variable or broad `git clean`.
- **Command forms:**
  - Start non-forced: `rm` / `rm -r` (no `-f`) on POSIX; PowerShell `Remove-Item -LiteralPath <path> -Recurse -Confirm:$false` (no `-Force`); `git worktree remove <path>` (no `--force`).
  - **Windows fallback (closed items only):** If the non-forced form fails *only* due to hidden, read-only, or partly removed content inside a checked target whose served items are all closed: for a **registered worktree**, use `git worktree remove --force <checked path>` (single `--force`; if registration stays, leave it and report it); for a **plain directory**, use `Remove-Item -LiteralPath <checked path> -Recurse -Force -Confirm:$false`. Record the result.
  - **Stop conditions:** Stop and report to the coordinator on any other request for input, operational failure (such as a lock or link escape), or policy refusal — never retry a policy refusal through another form, tool, interpreter, or session. Any other forced deletion requires Greg's recorded authorization **for that exact case and a permitted native route**; deleting outside the repo requires Greg's explicit word.
  - This adds no review, evaluation, FULL, or approval gate.

## Cross-project feedback

- Report every TermAl defect to TermAl via mailbox immediately (even if a workaround got past it): call, exact error/behavior, IDs, timestamps, workaround; report as a fix request asking for a tracked item ref. Report each distinct issue once and append later evidence to the same thread.
- Agents without mailbox access (e.g., read-only reviewers) include the report in their result for their parent to forward; if the mailbox itself fails, tell Greg.
- When TermAl reports an Engram defect, an agent that may write to the tracker files it in Engram (or notes on the matching item) and replies with the item ref and a one-line summary.

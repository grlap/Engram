# Retaining Worktree Evidence Before Removal

Linked worktrees store launcher runs in their Git admin directory and scratch in `target/tmp` — `git worktree remove` deletes all of them even without `--force`. Use this checklist both at cross-worktree citation time and before removing a worktree.

## Archive layout and citation-time custody

- Archive destination (main checkout resolved explicitly, never from cwd):
  - Landed work: `.evidence/<full landed commit>/<worktree name>/`
  - Pre-landing citation: `.evidence/provisional/<run id or provenance>/<worktree name>/` (never invent a commit; record mapping and note relocation on citing items if consolidated under the landed commit later)
- **Cross-worktree citation-time archival:** Any item citing a path under another worktree's `target/tmp` (harness, seed, results) must have it archived **at citation time** and cite the archive path (an unarchived pointer is not retained). The citer identifies the evidence; the worktree item's owner or lander copies and verifies it. Read-only reviewers and bounded test workers never write archives and hand references to their parent instead.
- Preserve relative structure: launcher runs under `review-runs/<run id>/`, scratch under `target-tmp/`, other cited paths under their worktree-relative path, including harnesses/seeds/configs.
- `.evidence/` is a retention archive only — never build, run tests, or run any `git clean` removing ignored files (`-x`/`-X`) in the main checkout that reaches `.evidence/` or `.logs/`.

## Pre-removal checklist (lander/owner accountable; Codex executes removal)

1. **Terminal preconditions:** Every run in the worktree has a terminal result, its outcome is recovered and recorded in Engram, and no notification or review use is pending ([run evidence retention](../../../../docs/development.md#record-for-the-host)). **Copying waives none of these three preconditions.**
2. **Quote decisive facts:** Quote into Engram notes/gates whatever any decision rests on so no raw file is the sole record.
3. **Copy only what open tasks still need:** Check open tasks' notes/gates (`show --notes --gates`, following continuations) and concrete retention records (closed-item citations alone create no retention; worktrees predating this rule require a full paginated `ls` sweep across every page and each open item's complete notes and gates, retaining anything ambiguous). Permitted copy source roots are the worktree, **its own Git administrative directory**, and its run directories. Copy — never move — resolving each path without following links outside those permitted roots; add missing files without overwriting existing archive files; verify byte-for-byte size and content match (any mismatch stops removal and escalates to the coordinator).
4. **Record & link:** Note the landed commit, old-to-archive path mapping (or "nothing retained" + scope checked) on the landing item, and add an attributed archive-path note on each citing open item.
5. **Link/junction check & removal:** If any junction/symlink resolves outside the worktree, stop and report to the coordinator (never unlink or recurse into it). Otherwise Codex removes the clean worktree via [Cleanup deletions](cleanup.md#cleanup-deletions) and the lander records the result.
6. **Later cleanup:** Once every task served by an archived file closes (or its recorded end condition passes), the last closer or coordinator sweep removes it (Codex executes directory removal) and records what was removed.

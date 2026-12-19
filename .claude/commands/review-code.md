---
name: review-code
description: Inspect Engram changes through every project reviewer lens without editing or running quality gates.
metadata:
  termal:
    title:
      strategy: default
---

Inspect the supplied clean candidate commit against its base. This is a
read-only, non-nesting review leaf.

**Do not edit files, mutate Git, run build/test/lint/format gates, mutate the
tracker, spawn agents, or launch nested review commands.** The writable
`/review-changes` parent owns all of those actions.

## 1. Discover the change set

Run only read-only inspection commands:

```bash
git show -s --format="%H %T %P" HEAD
git status --porcelain --untracked-files=all
git diff --submodule=diff BASE COMMIT
```

Run each of these as its own standalone command from the working directory,
one command per call. A Claude reviewer uses the Bash tool; the read-only
policy refuses its PowerShell tool. A Kimi reviewer runs shell commands only
through the Bash tool, which is bash, approved by the host gate for read-only
commands.
A Codex reviewer uses the default shell
of its `exec_command` tool (PowerShell on Windows) and does not ask for shell
`bash` or a Git Bash path: on Windows those can resolve to WSL, which may be
missing, and then every command fails before it runs. A read-only reviewer
delegated by TermAl runs under a read-only command policy. It governs which
commands run, not a Codex reviewer's shell:

- Do not add helpers the policy does not list, such as `cmp`, to a command or
  chain. A Claude or Kimi reviewer reads files with the Read, Grep and Glob
  tools; a Codex reviewer reads them with `Get-Content` or `rg` in its default
  shell.
- Do not retarget Git with `git -C`, `--git-dir`, `--work-tree` or
  `--namespace`. These are refused by design, because a repository chosen
  that way can carry configuration that runs programs.
- Do not use `git hash-object`; it can run configured clean filters. Use
  `git diff --no-index FILE_A FILE_B` to inspect content differences. Inside
  a repository it may apply end-of-line conversion and is not a byte-identity
  check. When raw bytes matter, report what the parent needs to verify
  directly under [section 3](review-changes.md#3-freeze-the-review-input).

Use only the parent's complete `source_id` for input identity. Take
`git_delta.sha256` as supplied. Never hash files, patches or command output.
Report a missing, incomplete or mismatched record as an evidence gap.

At the start and end, cite the record locator and check the commit, tree,
sole parent and clean checkout against the supplied record and base.
Read the whole committed diff, including added files, as described in
[/review-changes section 3](review-changes.md#3-freeze-the-review-input).
Report the root, diff scope and both boundary checks.

Review affected guidance and links in Markdown and the website, including
in mixed changes. Resolve new or changed repository links and fragments
against the frozen tree, including website URLs pointing to `master`.
Check relative links after moves.
For path or anchor changes, look up incoming references across the frozen
tree, including unchanged files. Check removed paths even when the only
change is deleting an asset. Check the intended section and numbered
suffixes. Adding a duplicate heading can redirect a working link. Flag
broken or misdirected links and conflicting instructions. Reviewers run no gates.

For every contribution touching [a link source](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry),
record two lists of repository-relative paths in your original structured
`notes`. In a family split, report both lists for your assigned paths.
List affected link targets, including non-Markdown targets. Separately
list files where headings or anchors are added, moved, renamed or removed,
including changes to generated anchors. Give both paths for a move.
Write `[]` for an empty list. A deleted path, new link source or heading
or anchor edit can affect incoming links even if the frozen tree has none.

If Git inspection is still refused and you cannot see some or all of the diff,
say so under Coverage in the result. Name what you could not see and how you
reviewed it instead, for example by reading the changed files. Matching boundary
identities do not show what changed or exclude transient edits, so they never
replace reading the diff. Report a refused identity command as an access gap;
do not invent a successful comparison or replace it with mandatory raw capture.

## 2. Load reviewer lenses

List every `.md` file under `.claude/reviewers/` and read each one. A Claude
or Kimi reviewer lists them with the Glob tool; a Codex reviewer runs
`rg --files .claude/reviewers -g '*.md'`, which works in any shell. Apply each
lens inline in this session. Do not create one child per lens.

**Trust existing systems. Solve observed problems.** Ask “What breaks if we
leave this unchanged?” Identify the requirement or invariant, show the
supported input or code path that violates it, and explain the impact.
A clear code path is enough even if nobody has reported an incident.

Look for code we can remove. Check what existing tools and libraries already
guarantee. Prefer the simplest fix that preserves the required behavior.
If you suggest another check, explain what the existing mechanism misses
and weigh the added complexity against the failure it prevents. Keep optional
simplifications and hypothetical improvements in **Informational**. They
do not block the change.

Apply [test discipline](../../.agents/skills/test-discipline/SKILL.md) across all lenses.
Respect the [local database trust boundary](../../docs/features/security-and-trust.md#local-database-trust-boundary).
Reopen an excluded premise only with a new path or requirement.

From [round four](../../.agents/skills/engram-integration/references/landing-authority.md#limited-impact-medium-findings),
assess each proposed deferral and each Medium you raise independently.
In your single structured result, include the finding, impact, decision
and reason in `notes`. Keep the original severity visible. The parent
owns tracker writes.

## 3. Project context

Engram V1 is a Rust, host-local concurrent execution-memory system:

- SQLite+FTS5 is canonical locally; projections are rebuildable.
- Immutable records are stored as RFC 8785 canonical JSON under a minted UUID
  id; a SHA-256 over those bytes is a content fingerprint, never an identity.
- Memory kind, authority, and delivery are orthogonal.
- Stable project identity unifies sessions/worktrees; task scope is shared and
  agent scope private.
- Claims are idempotent leases; immutable task events and monotonic cursors
  drive peer deltas.
- In the deferred report design, final report freeze requires participant
  contributions or explicit waivers.
- One capture feeds task delta, handoff, and report views; Engram owns
  host-local work, and external trackers are immutable snapshot references.
- Local tasks reference but never mirror external organizational tickets.
- In that target design, `report_ready` freezes report bytes and fingerprint; a
  separately requested publication freezes its target and idempotency key.
  Publication requires an adapter receipt; retry reuses the frozen payload.
- Actor/authority text from tools and skills is asserted context, not
  authenticated identity.
- Publication adapters (including the former unwired dummy), proprietary
  integration, cross-host sync, embeddings, real DLP, signing, service storage,
  and encryption are deferred.

Read `AGENTS.md`, `.agents/skills/engram-repo/SKILL.md`, and the relevant docs
when a change needs deeper context.

## 4. Output

Return one consolidated review:

```markdown
# Code Review — YYYY-MM-DD

## Changes Reviewed
- ...

## Coverage
- How the diff was seen (the Git commands that ran), or which changes could
  not be seen and how they were reviewed instead.
- The parent's `source_id` record locator, root, diff scope and read-only Git
  checks at both boundaries.
- In Coverage and TermAl's structured `notes`, explicitly confirm the
  ordered `--no-renames` path list, `cutover_class`, `landing_surface` and
  `authority_text` (none or the authority paths) for your assigned scope.
  Report any missing field or disagreement.
- For a package touching a link source, include both section 1 lists in
  Coverage and the original structured `notes`. Give affected targets and
  files with heading or anchor edits separately, using `[]` when empty.

## Actionable
### Critical / High
### Medium / Low

## Informational
- ...

## Reviewer Summaries
- Architecture:
- Memory model:
- Rust:
- Storage:
- Tracker integration:
- Security:
- Testing:

## Suggested Engram updates
- Proposals only; the parent must deduplicate against the tracker.
```

For every finding include severity, `file:line`, why it matters, and a fix
direction. Merge duplicate findings and name all lenses that caught them. If
clean, say `No tracker follow-up suggested.` Do not claim the tracker is up
to date.

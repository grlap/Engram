# Required Quality Gates and Review Cadence

## Required Quality Gates

Run the applicable checks below before handing off changes:

The launcher has two modes, for two different jobs:

- **Full landing validation:** `node scripts/test-launcher.mjs full --input commit` runs
  this whole sequence, with full logs on disk and metadata-only completion
  in context; diagnostics require explicit bounded inspection. It runs on
  the clean candidate commit to be landed, beside that commit's reviews.
  A changeset with a non-`.md` path needs this pass for landing.
  The launcher's input check uses
  complete `source_id` equality; there is no separate untracked-debris outcome.
- **Fast correction check:** `node scripts/test-launcher.mjs focused --
  COMMAND ARGS...` runs one command, typically the tests that cover what a
  fix touched, such as `focused -- cargo test --lib planning::detach`. Run
  it after each fix and before freezing the next input, so that a broken
  fix fails fast rather than in a full gate. It never stands in for the
  full run on a changeset that needs one.

See [launcher usage](../../../../docs/development.md#test-launcher) for completion delivery.

```bash
cargo fmt --check
cargo check
cargo clippy --all-targets --all-features -- -D warnings
scripts/test-rust.sh
node --test scripts/test-launcher.test.mjs
node --test scripts/mcp-dogfood.test.mjs
node --test scripts/control-dogfood.test.mjs
node --test scripts/parity.test.mjs
node scripts/check-doc-links.mjs
```

On Windows, use `pwsh -NoProfile -File scripts/test-rust.ps1` in place of
`scripts/test-rust.sh`; it preserves the same ordinary and scale-test
phases without the Unix-only file-descriptor-limit adjustment.

A changeset touching only `.md` files (docs, AGENTS.md, CLAUDE.md, skills,
commands) runs the link check instead of this sequence: no build step or
test reads Markdown except the link checker. Run it on the clean candidate through
`node scripts/test-launcher.mjs focused --input commit -- …` so that its complete `source_id`
is checked at completion; `/review-changes` gives the command. Both
reviewers still review it.

Never add an automated test or check that reads, pins or compares the
content of AGENTS.md, CLAUDE.md or another agent instruction file. Never add
a test that only pins text or mirrors the implementation, so that every
change must be edited twice; where a test is needed, it verifies observable
behavior.

No test reads a Markdown file to check that it contains given phrases.
General-purpose link validation and Git input identity checks may process
Markdown alongside other files.

Choose landing validation by changed file type:

| Changed surface | Required landing validation |
| --- | --- |
| Only `.md` prose, agent instructions, skills or review commands | Link check through the focused launcher |
| Executable tooling or examples, such as `.mjs`, `.ps1` or `.sh` | Full gate |
| Tests only, including a comment in a `.rs` test | Full gate |
| Runtime code, CLI implementation or schema | Full gate |
| Any other path, including configuration, lockfiles and fixtures | Full gate |

Exported `.engram/project.json`, `.engram/tasks/` and evidence packs stay in
the dedicated data worktree on the orphan data branch and are excluded from
code commits and code `source_id`. Code changes use the applicable gates and
reviews above. A data commit is never tested code or a landing candidate.
The [task-sync data branch](test-refs.md#task-sync-data-branch) rule governs each
data-branch commit and push.

A Markdown code block or quoted command is prose and does not trigger the
full gate by itself. Mixed or uncertain changes use the stronger applicable
checks. Focused correction checks do not replace landing validation.

After any gate failure, investigate the failing path and classify/fix or track
the actual defect. Do not normalize retries or call an intermittent failure an
acceptable flaky test. Intermittence is a symptom to diagnose, not a reason to
retry until green or quarantine a test.
On the focused open item you hold, record each executed gate once: `engram
work gate NAME` for a pass, or `engram work gate NAME --failed FAILURE --ref
opaque-reference` for bounded failure evidence. For a late gate on completed
work, any project-bound session records it once with `engram work gate NAME
--work-ref REF ...`, without claiming or reopening the item. Bare `gate NAME`
always means pass; when a failed check has no test id, use the check
command or check name as its `--failed` label. A failed gate is an
investigation, never a stop. For every failing test or check, classify the
cause and act in the same session:

- **Test or environment defect** (wrong assertion, stale fixture, host
  contention, missing prerequisite): fix it in the current changeset and
  rerun the gates.
- **Product defect**: for an in-scope defect on open work, record the failed
  check, diagnosis, correction and verification on the held item. Create a
  required child when separate ownership, independently scoped work or a real
  dependency warrants it, with the failing test as its acceptance criterion;
  block landing on that child when necessary. A small correction stays on the
  held item. Every in-scope defect must still be fixed before completion.
  Track a pre-existing defect outside the changed scope as an independent
  root, with its evidence and provenance. For a late failed gate on completed
  work, record the gate against that item and file an independent root
  follow-up (`engram work add "Follow up the late gate failure"
  --accept "<test> passes" --kind bug
  --label gate`); never make completed work its parent or reopen it merely to
  file the finding. Never delete, skip, or loosen the test to pass.

Report the classification for every failure before asking for a decision;
"the suite failed" alone is not a report.

## Review Cadence

Apply the adopted coordination rules in [agent pair workflow](../../../../docs/agent-pair-workflow.md#adopted-coordination-rules-2026-09-13-revision-1); the additional pilot proposal there is not an operating rule. Current user instructions and applicable project quality requirements govern execution. These rules do not grant commit, push, installation, or restart authority.

- The Merger may adopt completed Coder reviews under `/review-changes`
  section 6a and does not commission a new pair solely because master
  moved or complete READY packages were cleanly integrated.
- `/review-changes` runs parent-owned quality gates, freezes the worktree, and
  delegates exactly two `/review-code` reviewers from different vendors, one
  Codex and one Claude, or one such pair per family under the standing
  approval's family split, through TermAl with `writePolicy: readOnly`; at most
  one Kimi stand-in, for an unavailable Codex or Claude, as [landing authority](landing-authority.md#authority-and-git) describes; the parent may add the optional third review below.
- Kimi may give an optional third read-only review. The parent may
  commission it beside the pair on a round's frozen input; it is recommended
  for the first round of a changeset touching authority text,
  acceptance-evaluation enforcement, storage or migration, or a new subprocess
  or external surface, and decided case by case for a security-sensitive
  changeset, because the host cannot gate Kimi's network tools. It is spawned
  with the title `Kimi /review-code (optional third review)` and waited for
  through its own fan-in, apart from the pair's. It never counts toward the
  two reviews the standing approval requires, its absence or failure never
  blocks a landing, and none is commissioned on an input whose round has
  finished. Before landing it has returned, failed or been cancelled; the
  parent may cancel it to land. A justified in-scope finding of Medium or
  higher from it is fixed and reviewed again by the pair like any other
  finding; a justified Low or Note is handled as the standing approval's
  review condition describes. A finding of Medium or higher the parent
  refutes on evidence is recorded on the item with that evidence and goes to
  Greg, as the standing approval's review condition requires; showing it to
  the pair first is optional.
- A bounded execution worker may run the parent's logged gate batch once;
  it is not a third reviewer. The parent retains validation ownership,
  inspects and attributes results, and records gates. The worker must not
  edit source/index, retry automatically, or write the tracker. Use completion
  notifications and yield, not test-status polling; recover the existing run
  and verify its input identity before reusing results or starting another.
  See `/review-changes` for artifact locations and the execution contract.
- `/review-code` is a read-only, non-nesting leaf. It does not edit files, run
  quality gates, or mutate the tracker.

### Review scheduling

- Run the full gate and both reviews in parallel on the same frozen input. A
  failed gate discards those reviews.
- A changeset touching only `.md` files skips the full gate, as Required
  Quality Gates describes; both reviewers still review it.
- Before coding a new mechanism or a significant behavior change, the
  project coordinator chooses read-only design reviewers, who cover edge
  cases and real host (TermAl) behavior as described in the
  [architecture lens](../../../../.claude/reviewers/architecture.md).
  Run the review during the previous item's gate or review.
  For a security-sensitive item, the coordinator includes Kimi only case by
  case, because the host cannot gate Kimi's network tools.
- During an item's gate or review, do only non-mutating work on the next
  one: no worktree or index edits, and no claim or other change of this
  session's focus. Reading, planning and a read-only design review stay
  allowed. When two or more code items are ready, a TermAl worker session
  with its own claim and worktree implements the second, because one session
  has one focus.
- Fix rounds keep both reviewers: a fix for a Low can turn into a High. Their
  brief may point at the change since the previous freeze, but both review the
  whole input; under a family split, each family's pair reviews its whole
  family on the new freeze.

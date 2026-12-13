---
name: fix-bug
description: Diagnose and fix an Engram bug tracked in Engram.
metadata:
  termal:
    title:
      strategy: prefixFirstArgument
      prefix: Fix bug
---

Fix the Engram work item whose ref is supplied in `$ARGUMENTS`.

1. Run `engram work show $ARGUMENTS`. If missing or completed, report and
   stop.
2. Claim it with `engram work claim $ARGUMENTS`.
3. Read the referenced code, tests, docs, and relevant Engram skill sections.
   Confirm the defect and priority from evidence before editing.
4. If the report is a false positive, already fixed, or materially mis-scoped,
   explain why and ask for direction; do not silently close it.
5. Implement the smallest coherent fix. Preserve immutable versioning, frozen
   report retries, asserted-identity limits, local/external tracker separation,
   stable project identity, task-shared versus agent-private visibility,
   lease/cursor semantics, finalization barriers, and storage integrity.
6. Reuse an existing behavioral test if it fails before the fix and passes
   afterward. For a gap in coverage, follow [test discipline](../../.agents/skills/test-discipline/SKILL.md)
   and extend the smallest suitable case or add one that exposes the bug.
7. Invoke `/review-changes` for focused checks and both reviews on the
   frozen commit. For Markdown-only changes use the committed-input link check.
8. Apply the [review findings rules](../../.agents/skills/engram-integration/references/gates-and-review.md#review-findings).
   Fix outstanding in-scope Medium or higher findings and start a new
   round on the changed input with focused checks and both reviewers.
9. Record the evidence in `READY` and hand it to the Merger for final landing
   validation. After landing and any required acceptance evaluation, record
   what was delivered with `engram work done`. Never commit, push, or sync
   without explicit authority. This requires Greg's word or, for commit,
   push and install only, the standing approval in
   [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#authority-and-git),
   or, for a candidate commit only, its candidate-commits bullet, or, for a
   test ref or the data branch only,
   [remote test refs and data sync](../../.agents/skills/engram-integration/references/test-refs.md).

If `$ARGUMENTS` is omitted, run `engram work next` and ask which bug to take.

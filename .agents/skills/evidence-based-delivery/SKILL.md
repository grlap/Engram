---
name: evidence-based-delivery
description: Package and close engineering work from reusable evidence. Use for READY handoffs, evidence-based completion, landing evidence, test-rerun decisions, or workspace recovery that appears to invalidate an existing result.
---

# Evidence-based delivery

Use the project's evidence format, validation rules, and authority. Tie each
delivery decision to the original evidence for the source and behavior at issue.

## Keep one READY manifest

Maintain one manifest in the existing work record or handoff package. Use it
through integration and closure. Include:

- Work item and acceptance revision.
- Exact input identity as defined by the project, attested `--no-renames` in-scope path list, `cutover_class` (`none`, `projection_repair`, or `migration_required`), `landing_surface` and `authority_text` (`none` or affected authority paths).
- For packages touching a link source, include [both lists from the original reviews](../../../.claude/commands/review-changes.md#6-verify-freeze-and-collect-results). List affected targets and files with heading or anchor edits separately. Use `[]` for an empty list.
- For authority text, include the frozen base and commit, committed diff, and locator of the original list of governing paths with Git modes and blob IDs. Link both coordinators' `(a)` concurrences and Greg's `(b)` exact wording and consequence notice, all citing that locator. Include Greg's verbatim approval and source for any widening. The Merger performs and records [comparison `(c)`](../engram-integration/SKILL.md#engram-adoption-of-canonical-team-roles) during integration before pushing.
- Each criterion, its status, and links to the original evidence.
- For `md_only`, state that independent review suffices. Otherwise include each required check's host, command or mode, scope, result and eligibility for credit.
- Compact review pointers (`delegationId`, `resultId`, `submissionAttempt`, clean status) and finding dispositions (do not paste full review transcripts).
- Outstanding actions, their owners, and any evidence gaps.

Send READY through the project's handoff route with a pointer to the manifest.
The integration owner acts mechanically from the recorded manifest and tracker
state (never semantically inspecting product code or diff prose, and never
opening delegation review transcripts to re-audit reviewers) and records the
package's disposition in the manifest. Recover the existing package from the
work record or queue when a handoff is interrupted.

## Reuse evidence after workspace recovery

A result belongs to its measured input and scope. After a workspace rename,
recovery, or claim transfer, verify the recorded input still matches and
recover the original result through the supported evidence route. Apply any
host or freshness requirement the criterion actually carries. If the host
refuses a retained result, record the exact refusal and the gap it creates.

## Decide whether to rerun

Recover missing citations and results from the original runs before deciding
what is uncovered. Check whether the evidence covers the required input,
behavior, platform, and scope and meets any explicit host, registration, or
freshness requirement. Check for a relevant newer failure or source change.
Reuse evidence that still qualifies. For a remaining gap, name the missing
proof and run the narrowest project-supported check that supplies it.

## Write atomic acceptance criteria

Give each criterion one independently verifiable outcome. State its observable
result and any required platform, timing, or authority. Split implementation
behavior from validation, publication, live operation, or cleanup when those
need different evidence or owners. For a one-time installation, describe the
event to verify and the artifact installed.

## Close against the evidence

Keep the criteria and their original evidence on the item. For a landed
change, confirm both required reviews and any recorded unchanged-contribution
proof, the match between the verified final and landed `source_id`,
a terminal PASS for each required gate on that input,
the remote landing confirmation, and any installation evidence owed by the
criteria. For `md_only`, use the reviews and identity comparison without
a gate receipt. Never record an unrun check as passed. Explicitly bound
criteria still require their own evidence. Verify the Merger's landing
note against those records. Align the item's clean named root to the
landed input and reuse eligible registered verification. Obtain the narrowest qualifying check only when required
evidence is missing. For items without a landing, use their settled evidence
and any required registered checks.

Follow the project's [active acceptance policy](../../../docs/features/acceptance-evaluation.md#policy).
When it requires independent evaluation, use the host's eligible evaluation
route after landing and settling the required evidence, or directly on settled
evidence for work without a landing. Close with `done` once every criterion
is met and the required evaluation is recorded. Copy the recorded landing
values when applicable. With evaluation off, `done` records self-asserted
acceptance based on the evidence. Engram validates bound criteria against
host-observed verification and the current source. Criterion links cite
evidence for the reader and create no verification credit.

Keep the item open while recovering missing evidence. If the evidence shows a
source defect, land the follow-up fix and verify it before requesting a new
evaluation. Refer disputed, impossible or human-decision criteria to Greg.
Retain the artifacts needed for closure. Historical evaluations and completed
seals remain available as originally recorded.

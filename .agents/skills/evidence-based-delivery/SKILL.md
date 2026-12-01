---
name: evidence-based-delivery
description: Package and close engineering work from reusable evidence. Use for READY handoffs, acceptance evaluation, landing evidence, test-rerun decisions, or workspace recovery that appears to invalidate an existing result.
---

# Evidence-based delivery

Use the project's evidence format, validation rules, and authority. Tie each
delivery decision to the original evidence for the source and behavior at issue.

## Keep one READY manifest

Maintain one manifest in the existing work record or handoff package. Use it
through integration and closure. Include:

- Work item and acceptance revision.
- Exact input identity as defined by the project, attested in-scope path list, and `cutover_class` (`none`, `projection_repair`, or `migration_required`).
- Each criterion, its status, and links to the original evidence.
- Each check's host, command or mode, scope, result, and eligibility for credit.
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

For items that land a change, run acceptance evaluation **once after landing**
(not before merge): after the integration owner lands the change and records
verbatim landing metadata (`commit`, `remote`, `branch`, `pushed_at`,
`installed_build`, `landed_source_id`, and required-gate locator) on the item,
the implementation owner copies those landing values from that note, aligns its
evaluation root and checks for eligible registered evidence at
`landed_source_id` (obtaining the narrowest qualifying check where required
regardless of carry status), runs the project's independent evaluation route,
and closes the item with `done`. For no-code items with no merge or landing,
run acceptance evaluation directly once the required host-credited checks
settle in the item's named root. On a refusal or unmet criterion: escalate
`needs_human`, disputed, or impossible (`cannot be met`) verdicts to the
operator while the item stays open; supply missing non-code evidence (such as a
receipt or live observation) and re-evaluate when no source change is needed;
and ship a follow-up commit only for a source defect (recording owner and
release condition if pending). Keep any artifacts still needed until closure
completes.

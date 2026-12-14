---
name: team-coordination
description: Coordinate multi-session engineering work through handoffs, shared runners, and integration. Use when dispatch, capacity, or stalled work needs coordination across owners.
---

# Team coordination

See [team roles](../team-roles/SKILL.md) (and per-role references such as [coordinator](../team-roles/references/coordinator.md), [coder](../team-roles/references/coder.md), and [merger](../team-roles/references/merger.md)) for canonical project-agnostic role boundaries, single-writer `team-roster` governance, and immediate mechanical stale-READY pre-checks, subject to Engram's project-specific adoption and precedence rules in [Engram integration](../engram-integration/SKILL.md#engram-adoption-of-canonical-team-roles). Use the repository's own instructions for authority, review and landing
requirements, and cross-host execution and data exchange. Read the
instructions for each repository involved. Use the supported runner,
communication, and task-state routes those instructions identify.
Acts reserved to the user wait for the user's word; explicit user pauses, build and capacity limits, install and restart rules, and landing gates stay in force.

Treat a coordinator as a scheduler and recovery owner. It must not become a
serial approval point. The integration owner coordinates landing; approval
stays with the role named by the repository. Run independent tests and
reviews concurrently on DL560 and Windows B without a host-wide slot or GO.

Route [architectural decisions](../team-roles/SKILL.md#architectural-decisions) to the responsible Architect with any options already known. The Coordinator forwards the question, its impact and any available evidence immediately, then returns to scheduling and unblocking the team. The Architect investigates and compares options. The Architect returns the decision directly to the Coder and Coordinator. If the Architect is unavailable, the Coordinator routes the question to another Architect under the existing recovery rules. Only dependent work waits.

## No chatter — send mail only when the recipient must act

A mailbox message wakes the recipient and burns a full turn. Before sending, ask:
**"What concrete action must this recipient take right now?"** If the answer is
none, **do not send mail** — record status on the Engram item (`note --status`)
or the coordination board instead (neither wakes anyone).

- **Do not send:** "not ready yet", "my package failed so I have nothing for you"
  to a Merger who has no active handoff from you, "still working", "tests still
  running", "no update", "FYI", or "thanks / noted / ACK" replies (use mailbox
  receipt ACK, never a courtesy reply).
- **Send only when actionable:** a complete `READY` handoff, a concrete request
  for work or a decision, a direct answer to a session waiting on you as its
  named waker, or **withdrawing** a handoff the recipient is already acting on
  (so they stop wasted work).

## Keep work moving

Record each lane's owner and next action in the existing work record. For a
wait, name the exact dependency, what releases it, who or what wakes the
owner, and the recovery route. Use the host's completion notification where
available. On wake, verify the result in its original record and resume the
next action. Recover an existing run or handoff when delivery is interrupted.

At a scheduling decision, check current session and work status. Track active
work, blocked work and its release condition, and the next ready candidate.
Recover a dispatchable lane from its recorded next action. If the host and work
record disagree, report the discrepancy with the owner, last recorded action,
and observed state. Use existing automation for recurring coordination and
address concrete delivery gaps through the supported route. Keep routine scans
focused on work that changed or is pending.

## Schedule shared capacity

Dispatch independent work in separate workspaces when the project permits it.
Coordinate overlapping paths with their owners. On DL560 and Windows B, run
independent jobs without a shared runner queue; account for actual contention.
Once the review input is frozen, the author starts the required read-only
reviewers directly.

Use the project's supported runner and handoff channel for cross-host work.
Give the runner the exact input and check scope. Follow each repository's
rules for transferring work records. Recover the terminal result, artifact
locations, and diagnostics relevant to the next action. See
[Coder test execution](../coder-test-execution/SKILL.md) for test handoffs.

## Move ready candidates through integration

Use the existing integration queue and the candidate's
[READY manifest](../evidence-based-delivery/SKILL.md#keep-one-ready-manifest).
Order eligible candidates by dependencies, overlap, and available capacity.
The integration owner checks for conflicts, records the exact input
being validated, and follows local rules for reusing reviews and checks.
Group independent changes when the project's validation can account for each.

The integration owner is a purely mechanical role (typically a cheaper/weaker
model). It **never semantically reads product code or diff prose** (using only
command/scripted byte comparisons for carry proof without loading diff content
into context), **never opens delegation review results
(`termal_get_session_result`) to re-audit reviewers**, and **never edits
product code, tests, fixtures, documentation, or configuration** as a fix, even
for a one-line correction. It mechanically checks the recorded `READY` manifest
(non-zero criteria, clean review pointers + `0` open in-scope Medium+,
`cutover_class`, attested path list), applies clean commits onto current
`master`, runs the required landing gate, lands under landing authority, and
records verbatim landing metadata (`commit`, `remote`, `branch`, `pushed_at`,
`installed_build`, `landed_source_id`, required-gate locator) on the item for
the Coder to complete against the recorded evidence under the project's
acceptance policy. Any Git conflict or
single-package gate failure returns straight to the implementation owner with
the exact input, affected paths, and failing command/diagnostic locator (a
multi-package combined-tree failure routes to every package owner in the
failing tree or the Coordinator with application order), resuming only from the
worker-delivered result.

Assign implementation, including tests, documentation, and configuration, to
a coding model suited to the work. Follow the project's model and reasoning
guidance where provided. When transferring a repair because of a role or
model concern, verify the receiving session's effective settings. Involve an
architect for changes to durable meaning or unresolved design decisions
across component boundaries.

Keep responsibility through landing and any required live check or cleanup.
Name the owner and next action in the same work record when responsibility
changes.

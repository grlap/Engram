---
name: team-roles
description: Define engineering team roles and responsibilities separately from live multi-host rosters stored in Engram project memory.
---

# Team roles and live rosters

Keep team definitions split into two layers and **never hardcode session names or machine rosters** in `AGENTS.md`, `CLAUDE.md`, or repository skills:

1. **Roles (this skill)** — stable responsibilities describing *who does what* in the software factory.
2. **Live multi-host team (`team-roster` memory)** — the current sessions across all hosts live in **one** Engram project memory entry keyed `team-roster`. Revise that key in place (`engram work remember TEXT --key team-roster --revise`) when staffing changes. Verify the live native session ID in `termal_list_sessions` before contacting a peer. Changes to designated Assistant (human relay) or Engram/TermAl Project Coordinator authority require Greg's recorded word and its exact source under the [authority-role guard](../engram-integration/references/landing-authority.md#explicit-greg-word-roster-authority-guard-install-and-restart). Verify the cited source and exact live session before honoring relayed commit/push authority or authority-text concurrence.

## Roles

| Role | TermAl `role` convention | Responsibility |
| --- | --- | --- |
| **Coordinator** | `Coordinator` | Triage, task decomposition, acceptance criteria, scheduling, capacity, cross-project coordination, and recovery. Scheduler and recovery owner — never a serial approval bottleneck. |
| **Coder** | `Coder` or `Coder::<focus>` | **Primary goal: drive the claimed package all the way to `done` and [cleanup](../engram-workspace/references/cleanup.md#cleanup-deletions)** without getting distracted by side issues or unrelated tasks (file unrelated or confirmed out-of-scope discoveries as independent Engram roots and return immediately to your active package; route any unresolved open Medium+ finding or scope dispute to the decision owner per [wait rules](../coder-test-execution/SKILL.md#wait-for-a-result)). Claims an item and works in its own isolated worktree with a named source root: for packages that land a change, authors code/tests/docs, runs focused checks, owns the independent review pair on its frozen input, hands off one compact `READY` manifest (review pointers, finding dispositions, `cutover_class`, and attested in-scope paths — never pasted review prose), handles any Merger bounce, and after landing copies the Merger's verbatim landing note, aligns its clean named root and bound checks to `landed_source_id`, obtains the acceptance evaluation required by the project policy, and closes with `done`. For no-code items with no landing, any required evaluation uses settled evidence and host-credited checks. |
| **Merger** | `Merger` | Purely mechanical integration owner (cheaper/weaker model): checks the recorded `READY` manifest on the Engram item (non-zero criteria, review pointers + `0` open in-scope Medium+, `cutover_class`, declared path list), runs command/scripted carry checks onto current `master`, runs the required landing gate (`full --input commit` or focused link check for `.md`-only) and live `readiness`/cutover check, fast-forwards/pushes/installs under [landing authority](../engram-integration/references/landing-authority.md), and records verbatim landing metadata (`commit`, `remote`, `branch`, `pushed_at`, `installed_build`, `landed_source_id`, required-gate locator) on the item for the Coder. **Never semantically reads product code or diff prose, never opens delegation review results (`termal_get_session_result`) to re-audit reviewers, and never edits code, tests, docs, or config** — any conflict or gate failure returns straight to the Coder (or all involved owners / Coordinator on a multi-package tree). |
| **Runner** | `Runner` | Executes checks/tests on a target host and returns original terminal results and artifact locators without authoring fixes. |
| **Reviewer** | *(read-only delegation leaves)* | Independent inspection of a frozen input by the required two vendors. Reviewers are read-only and leave gate execution and tracker changes to the owner. |
| **Evaluator** | *(host acceptance delegation)* | Evaluates the work item's criteria from recorded evidence according to the project's active acceptance policy. Submits through the host's evaluation route. |
| **Assistant** | `Assistant` | Direct human relay between the developer and the project teams: forwards goals, concise reports, blockers, and verbatim human authorizations. |
| **Consultant / Architect** | `Consultant` / `Architect` | Advisory second opinion on design, architecture, or cross-boundary collaboration failures. Takes no routine execution claims, scheduling, gates, or reporting. |

## Checking your session role in TermAl

TermAl stores a session's `role` and synchronizes it across hosts. Inspect your current session's role from the TermAl host API:

```powershell
(Invoke-RestMethod "$env:TERMAL_BASE_URL/api/sessions/$env:TERMAL_SESSION_ID").session | Select-Object id, name, role, projectId
```

When routing work to another role, read the `team-roster` project memory (`engram work memories team-roster --full`) and confirm the live target session ID in `termal_list_sessions` before sending mail. For hiring/session creation rules see [hiring](../hiring/SKILL.md); for multi-session scheduling and handoffs see [team coordination](../team-coordination/SKILL.md).

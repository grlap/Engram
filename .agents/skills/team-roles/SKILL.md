---
name: team-roles
description: Define engineering team roles and responsibilities separately from live multi-host rosters stored in Engram project memory.
---

# Team roles and live rosters

Keep team definitions split into two layers and **never hardcode session names or machine rosters** in `AGENTS.md`, `CLAUDE.md`, or repository skills:

1. **Roles (this skill)** — stable responsibilities describing *who does what* in the software factory.
2. **Live multi-host team (`team-roster` memory)** — the current sessions across all hosts live in **one** Engram project memory entry keyed `team-roster`. Revise that single key in place (`engram work remember TEXT --key team-roster --revise`) whenever staffing changes; never maintain parallel roster files or per-session memory copies. Always verify the live native session ID from `termal_list_sessions` before addressing a peer. Changing which sessions hold the designated Assistant (human relay) or Engram/TermAl Project Coordinator authority requires Greg's recorded word cited with its exact source in `team-roster` (a prior audited authority commit counts only for the exact session it explicitly names), and the acting session must verify that citation before honoring relayed commit/push authority or authority-text concurrence; ordinary roster edits cannot transfer those authorities.

## Roles

| Role | TermAl `role` convention | Responsibility |
| --- | --- | --- |
| **Coordinator** | `Coordinator` | Triage, task decomposition, acceptance criteria, scheduling, capacity, cross-project coordination, and recovery. Scheduler and recovery owner — never a serial approval bottleneck. |
| **Coder** | `Coder` or `Coder::<focus>` | Claims an item, works in its own isolated worktree with a named source root, authors code/tests/docs, runs focused checks, owns the independent review pair on its frozen input, and hands off one complete `READY` manifest. |
| **Merger** | `Merger` | Integration owner: verifies `READY` manifests and original review/check evidence, checks unchanged-contribution carry, runs the final full gate, fast-forwards/pushes/installs under [landing authority](../engram-integration/references/landing-authority.md), and sends explicit feedback to the author when landing with partial acceptance (`>=50%` and `<100%` PASS). Never edits product code, tests, docs, or config as a fix. |
| **Runner** | `Runner` | Executes checks/tests on a target host and returns original terminal results and artifact locators without authoring fixes. |
| **Reviewer / Evaluator** | *(read-only delegation leaves)* | Independent inspection of a frozen input (two vendors for code review; independent evaluator for acceptance criteria verdicts). Read-only; never edits files, runs gates, or mutates the tracker. |
| **Assistant** | `Assistant` | Direct human relay between the developer and the project teams: forwards goals, concise reports, blockers, and verbatim human authorizations. |
| **Consultant / Architect** | `Consultant` / `Architect` | Advisory second opinion on design, architecture, or cross-boundary collaboration failures. Takes no routine execution claims, scheduling, gates, or reporting. |

## Checking your session role in TermAl

TermAl stores a session's `role` and synchronizes it across hosts. Inspect your current session's role from the TermAl host API:

```powershell
(Invoke-RestMethod "$env:TERMAL_BASE_URL/api/sessions/$env:TERMAL_SESSION_ID").session | Select-Object id, name, role, projectId
```

When routing work to another role, read the `team-roster` project memory (`engram work memories team-roster --full`) and confirm the live target session ID in `termal_list_sessions` before sending mail. For hiring/session creation rules see [hiring](../hiring/SKILL.md); for multi-session scheduling and handoffs see [team coordination](../team-coordination/SKILL.md).

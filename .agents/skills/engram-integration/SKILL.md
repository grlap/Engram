---
name: engram-integration
description: Prepare, review, gate, publish, and land exact Engram candidates, including standing approval, cutover, remote test refs, task-data sync authority, and review cadence.
---

# Engram integration

Read [landing authority](references/landing-authority.md) before committing, pushing, installing, running store cutover, or changing authority text. It carries Greg's standing approval, its limits, and commit-message rules. Read [remote test refs and data sync](references/test-refs.md) before publishing or consuming an integration or author test ref, or pushing the `engram-data` branch. Read [quality gates and review cadence](references/gates-and-review.md) for launcher modes, required checks, failure classification, and review rules.

For code review, run [review-changes](../../../.claude/commands/review-changes.md) in the active writable parent with read-only [review-code](../../../.claude/commands/review-code.md) leaves (Codex and Claude, at most one Kimi stand-in on recorded outage/limit, plus optional third Kimi review). For Coder-to-Merger handoffs, see [evidence-based delivery](../evidence-based-delivery/SKILL.md) and [coder test execution](../coder-test-execution/SKILL.md).

For changes to authority text, follow the exact-wording concurrence, Greg notice, and mechanical package comparison in [landing authority](references/landing-authority.md#authority-and-git). Use [engram workspace](../engram-workspace/SKILL.md) for cleanup and [engram use](../../../docs/skills/engram-use/SKILL.md) for task tracking and `engram-data` sync mechanics.

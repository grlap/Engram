---
name: hiring
description: Create, resume, or replace agent sessions for engineering work. Use when choosing a model, assigning a role, creating a root or bounded child session, or recovering a stalled owner.
---

# Hiring and session creation

Read the target repository's authority, capacity, claim, and review rules first. Only the project's coordinator creates or resumes a coordinated root session (API access is not authorization; non-coordinators report staffing needs instead). Creating a session grants no claim, execution, publication, restart, or landing authority. Reuse a healthy suitable owner before creating speculative capacity.

## Role and model policy

Choose exact model IDs from the target host's live catalog (never write `latest` or pin a retired Sol release). High reasoning is mandatory for coding — if a host cannot select and verify High (e.g., for Gemini Neon), that model is unavailable; never claim unverified settings. Independent review still requires two different vendors regardless of this table.

| Role | Allowed models | Reasoning |
| --- | --- | --- |
| **Runner** (checks & original evidence only, no fixes) | Codex **Sol** (ordinary); **Terra** (harder tasks) | Appropriate level, recorded |
| **Coding** (implement & own a full package) | Latest Codex **Sol** from host catalog; current **Opus** or **Gemini Neon** only under a recorded project exception | **High** (verified) |

For an authorized autonomous Coder root, send the exact live model ID and the matching pair of creation fields. Keep the approved sandbox unchanged.

| Provider | Reasoning | Automatic approvals |
| --- | --- | --- |
| Gemini | `geminiRequestedEffort: "high"` | `geminiApprovalMode: "yolo"` |
| Codex | `reasoningEffort: "high"` | `approvalPolicy: "auto-approve"` |
| Claude | `claudeEffort: "high"` | `claudeApprovalMode: "auto-approve"` |

Check the stored values before dispatch. On first use or resumption confirm the live model, effort and approval behavior during the first normal task operation. A successful call alone cannot establish the approval mode. For Gemini check `geminiReasoning.current` for the selected model. A requested or inherited level can fall back. Use `geminiEffort` only on the settings endpoint. Codex `never` and host `auto-approve` have different meanings. If settings disagree or an unexpected approval interrupts the task, report the mismatch to the Coordinator and preserve the session. Leave pending approvals to the operator. The host selects the delegated worker profile separately. Keep read-only roles and existing authorization boundaries intact.

## Create a session

- **Coordinated root.** Select one ready independent package and check host capacity and overlapping ownership. Send `POST /api/sessions` to the running TermAl host with `agent`, `name`, `projectId`, absolute `workdir`, exact `model` and the settings authorized for the role. Use the table above only when the project's rules already authorize autonomous coding with automatic approvals. For Codex, pass the approved `sandboxMode` separately. Preserve the original HTTP status and body. Never reconstruct missing receipt fields. Leave user preferences unchanged.
- **Operator UI root.** Only the operator creates this session. Without a raw HTTP receipt, confirm the exact model and all required settings in the opened session, even when selected from saved preferences.
- **Bounded subtask.** The parent uses `termal_spawn_session` for a read-only `reviewer`, an `explorer` or a `worker` with `isolatedWorktree` and a completion wait. The parent keeps the package claim. Children never land independently.

Use the supplied host address. There is no CLI `sessions create` or creation idempotency key. Never start another host as a workaround. The creation receipt confirms stored settings only. It cannot establish model availability or runtime behavior. See [TermAl root coding sessions](https://github.com/grlap/TermAl/blob/master/docs/features/root-coding-sessions.md).

## Verify, record provenance, and dispatch

1. **Check the session.** The Coordinator compares the original creation response with the request. Verify the returned session ID, `serverInstanceId`, project, resolved `workdir`, agent, exact model, effort, approval mode and applicable sandbox. Set and verify the descriptive `role` through `POST /api/sessions/{id}/settings` using the returned ID. Before reuse or resume, read the existing session and check the same fields and role against the assignment. Confirm capabilities in the live catalog.
   - For Gemini, compare the returned `session.geminiReasoning.requested` with the submitted `geminiRequestedEffort`. The host silently ignores `geminiEffort` on creation. The `geminiReasoning.inherited` value reflects a preference.
   - For Codex, read `sandboxMode` alongside `approvalPolicy`.
2. **Record on the work item.** Keep the creator name and ID, timestamp, route, project ID, resolved working directory, requested agent, model, effort, approval and sandbox settings, task-to-session mapping, HTTP status, returned session ID, revision, `serverInstanceId` and returned identity and settings. For reuse, cite the original record and add the current settings.
3. **Dispatch via mailbox.** The owner claims the item, creates its worktree and names its source root before editing. On the first turn of a new, reused or resumed Coder session, confirm and record the runtime model, High effort and effective approval behavior before coding. Use the session state and the result of the first ordinary tool operation the task already needs. A sandbox can deny an operation without a prompt. Such a refusal cannot confirm automatic approval.
   - For Gemini, require `geminiReasoning.catalogObserved` to be true and `geminiReasoning.current` to match the exact High option value for the selected model. A missing `current` leaves High unverified.
   - If settings differ or cannot be verified, or an unexpected approval appears, stop before coding and refer the session to the Coordinator. The Coordinator can correct Gemini effort through settings with `geminiEffort` between turns once the model has advertised that option. Never answer approvals for the user or create a duplicate to bypass a mismatch. If runtime proof is required before assignment, stop as unsupported.
4. **Recover uncertain transport.** On an uncertain root `POST`, reconcile root session inventory and provenance before deciding whether a root exists. Never blindly retry. On child spawn timeout or uncertain dispatch, call `termal_list_delegations` and recover the original delegation and result. Never respawn merely because the first call timed out or root inventory excludes children.

## Resume or replace without duplication

- Check actual session/provider state before acting (claims, old notes, or queued mail never prove execution). Respect explicit pauses and user-reserved actions.
- **Paused queue resume:** Coordinator API uses `POST /api/sessions/{id}/queue/resume` with an **empty/absent body** (executes current runnable head). Operator UI uses **Queue paused → Resume** (`"origin":"human"` + exact `pendingPrompts[0]` object + integer `sessionMutationStamp`). Coordinators must **never** fabricate `"origin":"human"` or retry a `409` stale selection — refresh queue state instead, identify the **resulting actual continuation**, and do not pile new messages into a paused queue. See TermAl [prompt queueing](https://github.com/grlap/TermAl/blob/master/docs/architecture.md#prompt-queueing) and [HTTP API](https://github.com/grlap/TermAl/blob/master/docs/architecture.md#http-api).
- **Unavailable owner.** Preserve its worktree, evidence and pending results. Use audited claim handoff or recovery before a replacement writes. Verify the replacement's model, reasoning and approval behavior on turn one and **report its actual accepted claim and START**. Never run competing writers, invent terminal events or use agent watchers.

See [team roles](../team-roles/SKILL.md), [team coordination](../team-coordination/SKILL.md), and [coder test execution](../coder-test-execution/SKILL.md).

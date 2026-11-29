---
name: hiring
description: Create, resume, or replace agent sessions for engineering work. Use when choosing a model, assigning a role, creating a root or bounded child session, or recovering a stalled owner.
---

# Hiring and session creation

Read the target repository's authority, capacity, claim and review rules first.
Only its assigned project coordinator creates or resumes a root for coordinated
work. API access and package readiness are not authorization. If you lack that
role, report the staffing need instead of creating a root.

Creating a session grants no task claim, execution, publication, restart or
landing authority. Reuse a healthy suitable owner instead of creating speculative
capacity.

## Select the role and model

Use only these role policies, subject to actual availability on the target host:

| Role | Allowed models | Reasoning |
| --- | --- | --- |
| Runner: execute checks and return original evidence without authoring fixes | OpenAI Codex Sol for ordinary work; Terra when the task needs greater intelligence | Select the reasoning level appropriate to the actual work and record it |
| Coding: implement and own a complete package | The latest Codex Sol selected from the target host's actual catalog under the governing team strategy's default and exception procedure; current Opus or Gemini Neon only under a recorded project exception | High |

Choose the exact current model ID from the target host's actual catalog; do not
write `latest` as a model ID or assume a familiar model exists. Greg's current
policy selects the latest available Sol, not a historically pinned Sol release.
The governing team strategy records that same current policy and its exception
procedure. Record an Opus or Neon exception instead of treating those choices as
ordinary alternatives. A role's list does not change the required
independent-review vendors or authorize a substitution.

High reasoning is a requirement, not a label. If the host exposes no supported way
to select and verify High for Gemini Neon, Neon is unavailable for that assignment;
do not claim the setting or silently accept an unknown effort. The same rule
applies to every other requested setting.

## Create the appropriate session

The coordinator first selects one ready, independent package and checks actual
capacity and overlapping ownership. Prefer reusing a healthy suitable root through
the coordinator's supported resume route.

For a new coordinated root, use **`POST /api/sessions` on the running host**. Send
the selected agent, name, project and absolute workdir, exact model and
role-appropriate settings as JSON. Use the supplied host URL and preserve the
original HTTP status and response body. Do not guess an address or reconstruct
missing receipt fields later.

There is no `sessions create` coordination-CLI subcommand. Do not start another
TermAl host as a workaround for creating a session.

An operator may use the **TermAl UI** to create and open a session for manual use.
The ordinary UI flow is not a coordinated-root route because it does not expose
the complete original HTTP receipt. When the operator later supplies work, select
or confirm the intended exact model in the opened session, then verify reasoning
effort and every other role-required setting before starting implementation. A
model sent from a saved preference still needs this confirmation.

For a bounded subtask, a parent may instead use `termal_spawn_session` for a
reviewer, explorer or worker under the delegation contract. A child is not an
independent landing owner; its parent owns the package and integration. Use an
isolated worktree for a writable worker and the existing completion wait.

The current request, response, errors and creation procedure are documented in
[TermAl root coding sessions](https://github.com/grlap/TermAl/blob/master/docs/features/root-coding-sessions.md).
That contract notes that creation alone does not validate model availability and
that the POST has no creation idempotency key.

## Verify and assign

Read the creation receipt and actual session, not only the request:

1. Before dispatch, confirm the returned session ID, host/server instance, project,
   resolved workdir, stored model and stored settings against the package. Check
   required capabilities against the actual host catalog. A new root has no runtime
   yet, so do not claim runtime application at this step.
2. Record on the package's existing work item the complete creation provenance:
   creator name and session ID, timestamp and route, project ID and resolved cwd,
   agent/model and every requested approval, sandbox and effort setting, purpose
   and task-to-session mapping, HTTP status, returned session ID, revision and
   serverInstanceId, and the returned session's relevant identity/settings. The
   API does not write this record automatically. Do not reuse historical session
   IDs as new-session examples.
3. Deliver the assignment through the supported mailbox/message route. The owner
   claims its item, creates its own worktree and names its source root before the
   first edit. On the initial turn, verify that the effective runtime model and
   settings match the assignment before implementation. If a package requires
   runtime proof before its assignment itself, stop as unsupported; do not invent
   a startup preflight or claim that creation supplied it.

If a root POST has an uncertain transport outcome, reconcile the root-session
inventory and provenance before deciding whether another root exists. Do not
blindly repeat it.

A spawn timeout or uncertain child dispatch is a different recovery case. The
parent first calls `termal_list_delegations`, recovers the original delegation and
child result through that exact record, and reuses its supported continuation.
Root peer inventory excludes child sessions, so absence there is not proof that
no child was created. Never spawn another worker merely because the first timed
out or is absent from the root list.

## Resume or replace without duplication

Check the current provider/session state and last concrete action. A claim, old
note or queued message alone does not prove work. For a paused ordinary queue, use
the session's **Queue paused → Resume** control in the TermAl UI. An authorized
ordinary API resume uses `POST /api/sessions/{id}/queue/resume` with an absent or
empty body and selects the currently runnable head when executed.

Exact operator selection is a separate human action. The UI Resume control supplies
the values for an eligible displayed head. Its POST JSON instead requires
`"origin":"human"` and a `humanChoice` whose `prompt` is the complete returned
`pendingPrompts[0]` object, preserving its fields and types rather than sending a
string, and whose `sessionMutationStamp` is the displayed stamp as an unquoted JSON
integer. A coordinator must not fabricate human origin or send an incomplete
`humanChoice`. A stale or unsafe selection returns `409`; refresh the current queue
and its displayed head/version instead of retrying that selection. Identify the
resulting actual continuation; do not merely send another message into a paused
queue. See TermAl's
[pause and Resume controls](https://github.com/grlap/TermAl/blob/master/docs/architecture.md#prompt-queueing)
and [HTTP route contract](https://github.com/grlap/TermAl/blob/master/docs/architecture.md#http-api).
Respect an explicit pause and reserved user actions.

If the owner is genuinely unavailable, preserve its worktree, original evidence
and pending results, then use the existing audited claim handoff/recovery route
before the replacement writes. Confirm the replacement's effective model and
reasoning on its initial turn and report its actual accepted claim and START.
Never run competing writers, manufacture a terminal event or use an agent watcher.

Use [team coordination](../team-coordination/SKILL.md) for capacity and handoffs
and [coder test execution](../coder-test-execution/SKILL.md) for checks and READY.

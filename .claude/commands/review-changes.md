---
name: review-changes
description: Run Engram quality gates, freeze the worktree, and obtain two independent reviews from different vendors (Codex and Claude, with at most one Kimi stand-in, for an unavailable Codex or Claude).
metadata:
  termal:
    title:
      strategy: default
---

Run from the writable parent session on a clean candidate commit. **Never delegate `/review-changes` itself** — the parent owns gates, freeze, fan-in, consolidation, and tracker updates. Delegate only read-only `/review-code` leaves (`writePolicy: { kind: "readOnly" }`). Never commit, push, rebase, or sync without explicit authority under [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#authority-and-git) or [remote test refs](../../.agents/skills/engram-integration/references/test-refs.md).

## 1. Confirm target

```bash
git status --porcelain --untracked-files=all   # must be empty for a clean candidate
git diff --no-renames --name-only BASE COMMIT
```

Stop if empty.

## 2. Launch parent-owned gates (parallel with step 4; yield only in step 5)

The gate and review steps below apply to the Coder's candidate. For a Merger integrating reviewed packages, [section 6a](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry) governs review adoption, combined failures, split holds and restart recovery. The Merger retains eligible reviews of unchanged contributions and skips the fresh review cycle in this command.

**Merger execution exception.** When a combined candidate requires a separate committed-input Markdown link check as well as `FULL`, run the link check first in the foreground. Only after an eligible `PASS` with matching admitted, before and after `source_id` values, launch `FULL` on that exact input in the same continuation using its normal completion channel. If either check fails or ends with `UNKNOWN`, follow section 6a and the [Merger procedure](../../.agents/skills/team-roles/references/merger.md#exact-input-gating-landing-and-post-push-completion).

Freeze the candidate identity (step 3) first, launch the gate here, then spawn the review pair (step 4) and register the fan-in wait (step 5) **before yielding**:
- **Code / tests / scripts / config:** `node scripts/test-launcher.mjs full --input commit` (on Windows the launcher runs `scripts/test-rust.ps1`; full stages in [gates and review](../../.agents/skills/engram-integration/references/gates-and-review.md#required-quality-gates)).
- **Completion-driven execution (no polling):** In a TermAl root session, use `--detach` without `--notify` (the admitted worker registers the host test-run wait; retain `completion=host-test-run-wait`, run dir in a **new run-specific subdirectory** under `git rev-parse --path-format=absolute --git-path review-runs` — never overwrite an earlier run's evidence — and `input.json`; a PID alone is not a durable completion handle; never poll, mail yourself, or retry an ambiguous wait POST). Before yielding, checkpoint in the parent work status the exact runner command, execution owner, durable completion handle (including the host wait ID), and artifact paths so a resumed parent can recover the original runner without a duplicate launch. Reserve `--detach --notify RECIPIENT_SESSION` for a root worker notifying a different session; bounded delegation workers run foreground checks. On hosts without background execution or completion notification, run the gate after step 3 and before step 4 (or block-wait on the same runner with a timeout based on the last comparable run's duration).
- **Bounded execution worker contract:** A bounded worker may run the logged gate batch once without becoming a reviewer or validation owner: no source/index edits, no duplicate runs or automatic retries, no tracker writes. The parent inspects results, records gates, and cites worker logs as attributed evidence (not parent-executed or host-attested).
- **Interruption & invalidation:** After interruption, recover the existing runner before launching (never launch a second batch because the first is quiet; an unestablished outcome is an evidence gap, not a pass). A mismatched or unavailable `source_id` is an evidence gap; never claim raw-byte coverage for Git-normalized tracked files. A review finding that changes the input while a gate still runs voids that gate (do not record finished stages as passes for the corrected input).
- **On failure:** A failed gate discards reviews of that input. Classify every failure (test/env vs in-scope product vs pre-existing out-of-scope), record the gate once (`engram work gate NAME --failed FAILURE --ref ...`), fix in-scope defects, and start a fresh round.

### Documentation-only changesets

If **every** changed path is `.md` (docs, `AGENTS.md`, `CLAUDE.md`, skills, commands), run the focused link check instead of the full gate — both reviewers still review it:

```bash
node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs
```

## 3. Freeze the review input

Independent reviews and landing gates run on clean candidate commits (staged inputs are for focused/pre-commit checks only). Reuse the launcher's complete admitted `source_id`, or capture it with `engram source --root ABSOLUTE_WORKTREE --json`. Record the locator, root, base commit, and changed paths (`git diff --no-renames --name-only`) on the Engram item and keep source/index unchanged through validation and review.

Reviewers cite that record locator at start and end, read the whole diff from base to commit (including added files), and verify via read-only Git checks that `HEAD` equals the commit and the checkout is clean. The parent compares those boundary checks against the launcher's admitted, before, and after `source_id` values on the same unchanged input. A known intervening edit invalidates the result; where correctness depends on a property Git normalizes (such as line endings), check that property directly. Candidate commits follow [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#candidate-commits), remote landing gates follow [test refs](../../.agents/skills/engram-integration/references/test-refs.md#test-refs-for-remote-runs), and review carry follows [section 6a](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry).

## 4. Spawn the review pair (parallel with gate)

Include the round number and any prior scope decision in the brief. For an
excluded premise, give the one-sentence reason and ask for a new supported
path or explicit requirement before revisiting it. Repetition alone needs
no extra task, schema change or round. From round four, give both reviewers the same
proposed deferrals and ask each to decide independently on those and on
any Medium they raise. Request the impact, decision and reason for each
in their single structured submission.

Use `termal_spawn_session` once per reviewer (`mode: "reviewer"`, `writePolicy: { kind: "readOnly" }`), choosing exact model IDs from the live host catalog per [hiring](../../.agents/skills/hiring/SKILL.md), with multi-line prompts (never put context on a single slash-command line):
1. **Codex**, title `Codex /review-code`
2. **Claude**, title `Claude /review-code`

- **Multi-line prompt:** On line 1, tell each reviewer only to read `.claude/commands/review-code.md` in the worktree and follow it. TermAl drops trailing context on a single slash-command line.
  - Put “Use only the supplied `source_id` for input identity. Never hash files, patches or command output.” on line 2.
  - Then supply the parent's complete `source_id` and record locator, item ref, root, base commit, candidate commit and scope, changed paths from `git diff --no-renames --name-only`, proposed `cutover_class`, `landing_surface` and `authority_text` with the declared scope, and changes since any prior round.
- **Unavailability stand-in:** Only if Codex or Claude fails due to a usage limit or outage (refusal text recorded on the item), spawn **Kimi** (`Kimi /review-code`) on the same freeze — max 1 stand-in per pair, never both. Never substitute platform subagents, shell commands, raw HTTP, or nested TermAl review sessions. A round that ends with fewer than two reviews that count (outside a valid stand-in) spawns no further reviewer.
- **Special cases:** For module family splits, optional third Kimi reviews (commissioned only while the round is still open; never on an input whose round has finished), Coder-review carry (`section 6a`), or authority-text package checks, read [review special cases](../../.agents/skills/engram-integration/references/review-special-cases.md).
- **Fix rounds:** Keep both reviewers on the whole new freeze.

## 5. Wait through TermAl fan-in and yield

Call `termal_resume_after_delegations` on the pair's delegation IDs (`mode: "all"`), report the wait ID and child session IDs, and end the turn. Whenever two review delegations cannot be established (whether an initial spawn fails for a non-qualifying reason, a qualifying Kimi stand-in also fails, or the one stand-in has already been used), retain and wait on every created reviewer and report the missing member as unavailable. (An optional third Kimi review gets its own separate wait.) Gate completion may resume the parent before the pair — handle gate failure under step 2 (discarding/cancelling running reviews); otherwise wait until TermAl resumes the parent with the pair's fan-in.

## 6. Verify freeze and collect results

1. Verify both reviewers cited the parent `source_id` locator with matching start/end Git boundary checks. For local landing gates, verify equal admitted, before and after `source_id` values from the launcher.
   - For a candidate with a deferred in-scope Medium, use the local gate on the exact standalone commit. The Merger cannot publish it under `refs/heads/test/`.
   - For a remote landing gate, apply all [integration test-ref conditions](../../.agents/skills/engram-integration/references/test-refs.md#test-refs-for-remote-runs) before pushing, including the review requirements. After an eligible push, run the remote full gate on that same complete `source_id` and verify all three observations.
2. Fetch both structured results (and any commissioned optional third Kimi review once returned) via `termal_get_session_result` — never infer clean from prose. If a required reviewer's submission is missing or failed due to a usage limit/outage and no stand-in has been used in that pair, record the refusal text, spawn Kimi on the same freeze, and re-wait through step 5; otherwise report the reviewer as unavailable without respawning. Before landing, any optional third review must have returned, failed, or been cancelled (parent may cancel to land).
3. Deduplicate findings and present:
   - `## Codex /review-code` (Status, Findings, Changed files, Commands run)
   - `## Claude /review-code` (same; plus `## Kimi /review-code (optional third review)` if commissioned)
   - `## Consolidated Action` (Critical/High/Medium in-scope; Low; Pre-existing out-of-scope; Notes)
4. Apply the [limited-impact Medium rule](../../.agents/skills/engram-integration/references/landing-authority.md#limited-impact-medium-findings) to the original structured decisions on this input. A deferral requires both reviewers' explicit agreement on the finding, impact and deferral in this round. If either decision is missing, even for a new finding, the finding stays open. Never ask a finished pair for a second vote. Follow step 7 for outstanding findings.
5. Before `READY`, require zero open in-scope Medium+ findings and explicit agreement in each counting reviewer's structured `notes` on all four fields. Check the ordered `git diff --no-renames --name-only` path list, `cutover_class`, `landing_surface` and `authority_text`.
   - For a family split, each pair attests its assigned paths and classifications. Verify complete coverage against the family map. Combine authority paths in Git order and take the strongest required gate and cutover (`migration_required` > `projection_repair` > `none`).
   - Missing or conflicting attestations block `READY`. Resolve discrepancies and obtain a fresh review under section 4. A prose follow-up cannot amend a submitted result.
   - Record the four attested fields, verified freeze `source_id`, finding dispositions and compact review references (`delegationId`, `resultId`, `submissionAttempt`, status) on the item. Keep full review prose out of the handoff.
6. If the change touches authority text, include the original governing-path list locator and references to both concurrences and Greg's exact wording and consequence notice citing it. Include any required verbatim widening approval and its source. Before pushing, the Merger records the [exact package comparison](../../.agents/skills/engram-integration/references/review-special-cases.md#authority-text-exact-package-check) during ordinary integration.

## 7. Record findings and continue

Follow the standing findings rule in [gates and review](../../.agents/skills/engram-integration/references/gates-and-review.md#review-findings):
- **Deferred Medium:** Record the [required disposition](../../.agents/skills/engram-integration/references/landing-authority.md#limited-impact-medium-findings) before handoff. Keep the separate P0 open and assigned.
- **Outstanding in-scope Medium+:** Fix before closure (record diagnosis, fix, and verification on the held item; use `--under` required child only when separate ownership/dependency warrants it — only the holder may add a required child, so a non-holder notes the finding on the item for the holder; never file an in-scope finding as `--optional`). An existing follow-up alone records provenance.
- **Pre-existing out-of-scope or unfixed Low:** Search Engram first (`ls --search`), then file as an **independent root** (no `--under`/`--optional`) with a provenance note (reviewed item ref/title, evidence, base-commit proof / why out-of-scope or deferred). Confirmed pre-existing out-of-scope findings do **not** block landing.
- **Rejected finding:** Record evidence and cancel with a reason (with parent waiver / `update CHILD --reject` if required). Any **outstanding in-scope Medium+ finding left unfixed, including a rejected one, still goes to Greg** per [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#authority-and-git) (cancelling/waiving a child never overrides that rule). Never add children to completed work or reopen it merely to file a finding.
- **Next iteration:** Only when this writable parent is also the implementer, continue directly into the fix and next review round without waiting for another prompt. A review-only parent hands findings to the implementer instead of assuming write authority. Pause for a real blocker, disputed acceptance, or a decision outside agreed scope or authority. Review completion grants no Git or external-action authority.

## 8. Record landing metadata

Whoever executes the push and any install (such as the Merger) copies every landing value directly from command output and records them verbatim in a note on the item (never type or expand from a short hash): `commit` (`git rev-parse HEAD` run **after** the push), `remote`/`branch` (confirmed by running `git rev-parse REMOTE/BRANCH` after the push and verifying it equals `commit`), `pushed_at` (UTC clock read in the push command), `installed_build` (`build_fingerprint` reported by `engram readiness --json` on the installed binary), `landed_source_id` (`source_id` from `engram source --root <clean landed checkout> --json` run after the push, matching the required landing gate's after-execution/completion `source_id`), and the gate run's recorded locator. When the Coder later runs `done`, it copies `commit`, `remote`, `branch`, `pushed_at`, and `installed_build` verbatim from that recorded landing note (or directly from its own command output when landing directly).

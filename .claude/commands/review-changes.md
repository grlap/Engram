---
name: review-changes
description: Freeze the Engram candidate, run any required focused checks, and obtain two independent reviews from different vendors (Codex and Claude, with at most one Kimi stand-in, for an unavailable Codex or Claude).
metadata:
  termal:
    title:
      strategy: default
---

Run from the writable parent session on a clean candidate commit. **Never delegate `/review-changes` itself** — the Coder owns the freeze, any required focused checks, review pair, findings and tracker updates. The Merger owns final validation. Delegate only read-only `/review-code` leaves (`writePolicy: { kind: "readOnly" }`). Never commit, push, rebase, or sync without explicit authority under [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#authority-and-git) or [remote test refs](../../.agents/skills/engram-integration/references/test-refs.md).

## 1. Confirm target

```bash
git status --porcelain --untracked-files=all   # must be empty for a clean candidate
git diff --no-renames --name-only BASE COMMIT
```

Stop if empty.

## 2. Launch focused checks for review

The Coder freezes the input in step 3 first. Launch any required checks on that commit, start both reviewers in step 4 and register the wait in step 5 before yielding. Focused checks need no Merger slot. Do not run `FULL` as part of a Coder review round.

- **Code, tests, scripts, configuration or mixed changes.** Select [targeted checks](../../.agents/skills/coder-test-execution/SKILL.md) for the changed behavior. Run each with `node scripts/test-launcher.mjs focused --input commit -- COMMAND ARGS...`. Record what each check covers.
- **Markdown only.** For [`md_only`](../../.agents/skills/engram-integration/references/gates-and-review.md#required-landing-validation-by-changed-surface), go directly from the freeze to the review pair. Both reviewers inspect the full diff, including changed links and anchors. Register only the review wait. Keep the freeze, authority and acceptance rules in force. No focused check, separate link run or `FULL` is required.

In a TermAl root session, add `--detach` before the `--` separator and omit `--notify`. Do not retry an ambiguous wait registration. For each run retain `completion=host-test-run-wait`, the wait ID, the new run directory under `git rev-parse --path-format=absolute --git-path review-runs` and `input.json`. Checkpoint these with the exact command and execution owner in the parent work status before yielding. A PID alone cannot recover a result. Never overwrite another run, poll or mail yourself.

Reserve `--detach --notify RECIPIENT_SESSION` for a root worker notifying a different session. A bounded execution worker may run the logged checks once in the foreground, without source, index or tracker writes, retries or review duties. The parent owns validation, inspects results and records worker logs as attributed evidence. On hosts without background execution or completion notification, run checks in the foreground between steps 3 and 4 or block on the same runner using the last comparable duration to set the timeout.

After interruption, recover each existing run before launching another. Missing results or mismatched or unavailable `source_id` values leave an evidence gap. Never claim raw-byte coverage for Git-normalized files. Keep the reviewed input unchanged until the checks settle. Evidence from an earlier version cannot verify a changed input.

If a Coder check fails, discard reviews of that input. [Classify each failure](../../.agents/skills/engram-integration/references/gates-and-review.md#recording-gates-and-classifying-failures), record it once with `engram work gate NAME --failed FAILURE --ref ...`, fix in-scope defects and start a fresh round.

### Merger integration only

After `READY`, the Merger verifies [required landing validation](../../.agents/skills/engram-integration/references/gates-and-review.md#required-landing-validation-by-changed-surface) on the exact final commit. Apply [section 6a](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry) before adopting a review, including its link comparison for Markdown, website and mixed changes. Return lost base coverage to the Coder, split sibling-only conflicts and verify the clean final identity. Reuse eligible passes on that exact input. Only the Merger queues `FULL` for candidates beyond Markdown, standalone or combined. Section 6a also governs combined failures, split holds and restart recovery. Keep eligible reviews of unchanged contributions. Only the Coder obtains fresh reviews for a returned change.

A Markdown member adds no gate to a mixed batch. If another requirement calls for a separate committed-input link check as well as `FULL`, run the link check first in the foreground. Only after an eligible `PASS` with matching admitted, before and after `source_id` values, launch `FULL` on that exact input in the same continuation using its normal completion channel. If either check fails or ends with `UNKNOWN`, follow section 6a and the [Merger procedure](../../.agents/skills/team-roles/references/merger.md#exact-input-gating-landing-and-post-push-completion).

## 3. Freeze the review input

Independent reviews and landing gates run on clean candidate commits (staged inputs are for focused/pre-commit checks only). Reuse the launcher's complete admitted `source_id`, or capture it with `engram source --root ABSOLUTE_WORKTREE --json`. Record the locator, root, base commit, and changed paths (`git diff --no-renames --name-only`) on the Engram item and keep source/index unchanged through validation and review.

Reviewers cite that record locator at start and end, read the whole diff from base to commit (including added files), and use read-only Git checks to verify that the commit and tree match the supplied `source_id`, the sole parent equals the base and the checkout is clean. The parent compares both boundaries with the recorded freeze. Compare each required run's admitted, before and after `source_id` with that same record. A known intervening edit invalidates the result; where correctness depends on a property Git normalizes (such as line endings), check that property directly. Candidate commits follow [landing authority](../../.agents/skills/engram-integration/references/landing-authority.md#candidate-commits), remote landing gates follow [test refs](../../.agents/skills/engram-integration/references/test-refs.md#test-refs-for-remote-runs), and review carry follows [section 6a](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry).

## 4. Spawn the review pair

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
  - If the package touches a link source, ask each counting reviewer in every family to include both link-coverage lists from `review-code.md` section 1 in their original structured `notes`, using `[]` for each empty list.
- **Unavailability stand-in:** Only if Codex or Claude fails due to a usage limit or outage (refusal text recorded on the item), spawn **Kimi** (`Kimi /review-code`) on the same freeze — max 1 stand-in per pair, never both. Never substitute platform subagents, shell commands, raw HTTP, or nested TermAl review sessions. A round that ends with fewer than two reviews that count (outside a valid stand-in) spawns no further reviewer.
- **Special cases:** For module family splits, optional third Kimi reviews (commissioned only while the round is still open; never on an input whose round has finished), Coder-review carry (`section 6a`), or authority-text package checks, read [review special cases](../../.agents/skills/engram-integration/references/review-special-cases.md).
- **Fix rounds:** Keep both reviewers on the whole new freeze.

## 5. Wait through TermAl fan-in and yield

Call `termal_resume_after_delegations` on the pair's delegation IDs (`mode: "all"`), report the wait ID and child session IDs, and end the turn. Whenever two review delegations cannot be established (whether an initial spawn fails for a non-qualifying reason, a qualifying Kimi stand-in also fails, or the one stand-in has already been used), retain and wait on every created reviewer and report the missing member as unavailable. (An optional third Kimi review gets its own separate wait.) A focused check may finish before the pair. On failure follow step 2 and cancel outstanding reviews. Otherwise wait for both reviews and all focused checks, in either order.

## 6. Verify freeze and collect results

1. Verify both reviewers cited the parent `source_id` locator with matching start/end Git boundary checks. Cite the pair and freeze in `READY`.
   - For every package touching a [link source](../../.agents/skills/engram-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry), including mixed packages, verify that each counting reviewer's original structured `notes` contain both lists. An omission from a required original review blocks `READY` and requires fresh review under section 4. If only the manifest omitted a list, restore it from the original notes. Combine all families into two separate lists in `READY` — the union of affected targets and the union of files with heading or anchor edits. Write `[]` for an empty list. The section 6a deletion rule applies even when no link source changed and no lists are required.
   - For `md_only`, omit the launcher receipt. For other changes require a passing result for every required focused check with matching admitted, before and after `source_id` values. For each run include commands, coverage, results and artifact locators in `READY`.
   - After handoff the Merger verifies the same three identities for each landing gate on the final input. For a deferred in-scope Medium the Merger must validate the exact standalone commit locally under its surface rules and cannot publish it under `refs/heads/test/`.
   - For a remote landing gate, the Merger applies all [integration test-ref conditions](../../.agents/skills/engram-integration/references/test-refs.md#test-refs-for-remote-runs) before pushing, including the review requirements. After an eligible push, the Merger runs the remote full gate on that same complete `source_id` and verifies all three observations.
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

Whoever executes the push and any install (such as the Merger) copies every landing value directly from command output and records them verbatim in a note on the item (never type or expand from a short hash): `commit` (`git rev-parse HEAD` run **after** the push), `remote`/`branch` (confirmed by running `git rev-parse REMOTE/BRANCH` after the push and verifying it equals `commit`), `pushed_at` (UTC clock read in the push command), `installed_build` (`build_fingerprint` reported by `engram readiness --json` on the installed binary), `landed_source_id` (`source_id` from `engram source --root <clean landed checkout> --json` run after the push, matching the validated final `source_id`), and the recorded locator for each required gate. For `md_only`, cite the review and final identity evidence instead of a gate locator. When the Coder later runs `done`, it copies `commit`, `remote`, `branch`, `pushed_at`, and `installed_build` verbatim from that recorded landing note (or directly from its own command output when landing directly).

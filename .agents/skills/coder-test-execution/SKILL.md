---
name: coder-test-execution
description: Implement code and run meaningful tests without babysitting long-running commands. Use for test selection, completion notification and READY handoff.
---

# Coder test execution

**Primary goal — drive your package to completion:** Own the claimed item through implementation, checks, review, landings that apply, acceptance under the project's policy, `done`, and cleanup. File unrelated or confirmed out-of-scope discoveries as independent tracker roots and return to your own delivery. Keep the decision-owner routing and named wake below for unresolved open Medium+ findings and scope disputes.

For a new mechanism or a significant behavior change, the item states the goal, the observed problem, the proposed behavior and its cost before code.

Every new check, audit, validation or full read names its production caller and the operation that triggers it.

1. Discover the project's own instructions, build commands, launcher and any changed-path/test mapping it has. Use those existing contracts and real commands; do not create another launcher, gate or selection guarantee.
2. Own the code, build and tests for the changed behavior. Choose the cheapest check that catches the regression in a supported workflow. Widen the targeted suite when the change crosses component boundaries. Run the code and check its observable effects. Avoid assertions that pin source text, line counts or layout. For a source-processing tool, run it on a fixture and check its output. The `source_id` binds a result to the input it exercised. For a performance regression, count the operations the code performs. Never use real-time timers, sleeps, or wall-clock completion deadlines (such as expecting an operation to finish within 60 seconds) in tests; test timeouts and expirations by advancing an injected/controlled clock and checking event order, and test concurrency with explicit synchronization. If machine speed alone can make a check fail, replace that check with a deterministic one. Run the project's formatter before freezing a candidate.
3. Run focused checks in the owned worktree with the correct cwd and environment. To run them on a remote runner, hand it the exact commit: where the project's instructions let you push your candidate as a test ref, push it under the conditions those instructions set and give the runner the ref and commit id, and delete the ref once the evidence is recorded; otherwise use the transfer the instructions name. Send the job through the host's existing remote mailbox to the runner's registered native session on that host; never open a side SSH/SCP remote shell or file copy. The runner returns its terminal result and artifact locators through the same supported route. Do not edit the tested input while it runs and never cancel a running test to end a turn. Where a tool offers it, prefer the option that reports every failure in one run, so one run shows them all.
4. Choose the completion shape before launch. When the project supports a background/detached run with an own-run completion notification, use it: after the start receipt, end the turn and wait for that exact completion. When no such notification exists, disclose it and use the supported foreground completion or existing recovery route. Recover an existing run instead of rerunning it. Do not poll, sleep, tail logs or issue progress loops. A message may not be able to interrupt a foreground wait, so this choice can't be corrected after launch.
5. Keep full logs as runner artifacts; bring only bounded failure diagnostics into context. Classify product, test/fixture or environment failure. Fix what the package owns in the owning worktree, rerun the affected checks, and route the rest as the project's instructions say. Never retry until green or weaken coverage.
6. READY includes exact commit/tree, attested in-scope path list (`git diff --no-renames --name-only`), `cutover_class`, one line on why the selection covers the change, commands, results, artifact locators, remaining gaps, and compact review pointers (`delegationId`, `resultId`, `submissionAttempt`, status) plus finding dispositions recorded by the review parent before READY. Integration owns the final required landing validation of the combined change; no duplicate whole-suite run beforehand, unless the project's instructions require one.

After landing, align the named source root with the exact `landed_source_id` in the Merger's record and follow [Close against the evidence](../evidence-based-delivery/SKILL.md#close-against-the-evidence). Reuse eligible registered evidence and run a committed-input check only when required evidence is missing. Request the required acceptance evaluation when the evidence has settled. For work without a landing, request it on settled evidence in the existing named root when required. Use the host's completion notification or send `READY: evaluation` to the coordinator with the item, run and verification locators when the evaluation needs a later turn.

## Wait for a result

Every wait names one session to wake, the exact result, and what delivers it directly to the waiter: the host's own completion (a test-run wait or a delegation wait) or a named session; no polling. Independent tests on DL560 and Windows B run concurrently without waiting for a host-wide slot or GO; respond to actual resource contention. A foreground run the turn itself waits on is not a wait on another session. No watcher; a coordinator assigns any unnamed wait immediately. After every review pair, an implementing parent fixes in-scope, undisputed findings at once. Any open Medium or higher that it does not fix, because it is disputed, out of scope or needs a decision, the review parent sends DIRECTLY to the decision owner, with the candidate, the finding and the requested ruling; that ruling back to the review parent is its waker. No watcher and no new gate.

## Report Clippy findings early

For Rust changes, use the affected platforms; shared-only Rust keeps its usual single-platform Clippy, and non-Rust changes get no additional check.

Run cargo check --all-targets --all-features early as a blocking check. Run Clippy early on each affected platform without promoting warnings to errors. Report its findings with file and line locations, assign their fixes, and fix them next round; Clippy warnings do not block a check-in or landing. Compile errors, nonzero tool failures, builds and tests still block. The Clippy step preserves its actual exit and the run continues after warnings.

Use `cargo clippy --all-targets --all-features --message-format=json -- --cap-lints warn` for the Clippy step, without `-D warnings`.

No project names are hardcoded here: each repository's own instructions and launcher documentation define its applicable gates and repository-specific commands.

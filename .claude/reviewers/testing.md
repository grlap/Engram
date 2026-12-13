# Testing Review

Focus on behavioral contracts, deterministic failure cases, and meaningful
cross-platform coverage.

## Check

- Apply the [seven test decisions](../../.agents/skills/test-discipline/SKILL.md#seven-decisions-before-adding-work-to-the-suite).
  Name the regression and the assertion that would catch it. Missing coverage
  alone is at most Low. Rate actual defects separately and preserve required evidence.
- Challenge unnecessary setup and oversized fixtures. For demonstrated,
  unjustified recurring cost, report Medium and show how to retain coverage
  more cheaply. A slow run alone cannot establish that finding.
- SQL fixtures can exercise reachable states or promised diagnostics under the
  [local database trust boundary](../../docs/features/security-and-trust.md#local-database-trust-boundary).
- Report as Medium, for deletion, any test that reads a Markdown file and
  asserts that it contains given phrases, table rows or markers, and any test
  that only pins text or mirrors the implementation without verifying
  observable behavior, so that every change must be edited twice. Never ask
  for such a test. General-purpose checks that process Markdown uniformly,
  such as link validation or review input fingerprinting, are not such tests
  (Greg, 2026-11-07, relayed by Engram::Asistant in mailbox 43498a6e #490,
  #495 and #498: 'Poprawic reviewers aby nigdy to nie wróciło.').
- Report a test that asserts on implementation text or shape instead of runtime behavior; do not request such a guard (`source_id` is exempt).
- Canonical JSON tests cover key ordering and malformed input; identity tests
  preserve minted ids independently of bytes, and fingerprint tests compare
  content without treating a fingerprint as a record id or corruption check.
- Storage tests cover idempotent insert, immutable collision, transaction
  rollback, unknown schema handling, and index rebuild where implemented.
- When implementing the deferred publication capability, tests cover identical
  retry, same-key/different-payload conflict, missing receipt, adapter failure,
  and superseding report intent.
- State-machine tests reject invalid transitions. When implementing deferred
  report freeze/publication, they preserve frozen reports after publication
  failure and block report freeze for an unaccounted participant.
- Coordination tests cover two connections contending for one live lease,
  expiry/recovery, idempotent claim replay, and ordered deltas.
- Context tests cover pinned-budget overflow failing closed.
- Report as Medium, for rewrite or deletion, any test that uses a real-time
  timer, sleep, or wall-clock completion deadline (for example, expecting an
  operation, child process, or check to finish within N seconds such as 60s, or
  asserting real-clock elapsed time). Never ask for a wall-clock timer test.
  Test timeouts, expirations, and retries deterministically with an
  injected/controlled clock or explicit state/timestamps; test concurrency with
  explicit synchronization (barriers, channels, locks); test performance by
  counting operations (Greg, 2026-11-30).
- Tests avoid timing, global-state, order, ambient network, and machine-specific
  assumptions.
- Do not use arbitrary sleeps, retries, quarantine, or timeout inflation to
  conceal nondeterminism.

Missing functionality that is explicitly deferred is not a test gap. Report
freeze and publication are deferred; do not demand retaining disconnected
barrier/report types or dummy-adapter tests as shipped coverage.

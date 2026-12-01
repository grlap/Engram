# Landing authority

## Authority and Git

- Never commit, push, rebase, or force-push without explicit user
  permission. Read-only Git inspection is always allowed. The standing
  approval below is such permission for commit, push and install only, the
  candidate-commits bullet for a candidate commit only, the two test-ref
  sections in [remote test refs and data sync](test-refs.md) for their own
  pushes only, and the task-sync data-branch section there
  for its own commits and pushes only; none covers a rebase, force-push or
  history rewrite.
- Standing approval: once all of these hold, fast-forward master to the
  gated candidate commit without asking. Push and install it as described
  below and report the landed commit to Greg afterwards:
  - the full gate's required checks pass on the exact clean candidate commit
    being landed. Its input check confirms equal complete `source_id` values at
    admission, before execution and after execution. Any difference,
    including a new non-ignored untracked file, fails that check. No input
    has changed since the run; a changeset touching only `.md` files instead
    passes the link check on that commit, with its input
    `source_id` checked at completion;
  - the latest review round from two independent read-only reviewers of
    different vendors, Codex and Claude, on that same clean candidate commit,
    has no outstanding in-scope finding of Medium or higher, and every
    in-scope finding of Medium or higher from earlier rounds was fixed and
    reviewed again; a Low or a Note need not be fixed before the landing,
    and a Low left unfixed is filed as its own item; while Codex or Claude is
    unavailable (a usage limit or outage, recorded on the item with the
    refusal text), Kimi stands in for the unavailable reviewer, Kimi never
    stands in for both reviewers of the same round, and every other condition
    is unchanged; any out-of-scope finding was filed as an
    independent root with provenance.
    For a large input, the parent may instead split one round by module
    family across up to three Codex and Claude reviewer pairs running in
    parallel on the same verified freeze. Its family map, recorded on the
    item before the round, assigns every path the change touches against
    its base (added, modified, deleted or mode-changed, and both sides of a
    rename), with integration seams as their own family, to exactly one
    pair. Such a round meets this condition only when every family's pair
    has delivered two reviews that count, the Kimi stand-in rule above
    applying within each pair, and all the pairs' findings together leave
    no outstanding in-scope finding of Medium or higher. Each pair reviews
    its whole family, and a fix round re-runs every family's pair on the
    new freeze.
    A clean latest round completed by the Coder on a verified frozen
    package before its complete READY handoff also counts when the Merger
    cleanly carries its reviewed changes onto current master under
    `/review-changes` section 6a. Master movement, including executable,
    build-input or governing changes, does not by itself require a new review
    pair. A recorded unchanged-contribution proof may establish a clean
    carry when another part of the same text file changed. The Merger owns
    the dependency/conflict assessment; another project's coordinator need
    not attest it. Several complete READY packages may be integrated
    together when each meets section 6a and no unreviewed change is added.
    Conflicts or changed package content return to the Coder. An adopted
    round never carries a gate, a check, readiness or an acceptance evaluation.
    An in-scope finding of Medium or
    higher left unfixed, even one rejected on evidence, goes to Greg;
  - for each item in the changeset independently, the newest applicable
    recorded independent acceptance evaluation — covering that item's current
    acceptance criteria, current evidence (with no newer failing check or
    criteria/binding revision invalidating it), and the exact final candidate's
    complete `source_id` — achieves a landing eligibility score of at least
    50% (`>=50%`) of all of that item's criteria (a zero-criterion item does
    not qualify), and every criterion counted as passed that is bound to
    host-observed verification has that host-observed evidence. Landing
    eligibility score is the item's evaluated PASS count over all current
    criteria, with one narrow provisional rule: a criterion that only the
    landing itself can satisfy — namely that the change is committed, pushed,
    on master, or installed (never one needing the build running, a restart, or
    a live or remote observation) — counts provisionally as passed **only when
    every non-landing-only criterion on that item passed** (so provisional
    credit can never unlock `>=50%` over a failed non-landing-only criterion;
    for a single-criterion landing-only item, all zero other criteria pass);
    the landing then makes it true, and completion still requires a
    post-landing evaluation. When an item's landing eligibility score is
    `>=50%` and `<100%` (including ordinary incomplete, pending, or
    post-landing unmet criteria, even if marked `fail` on the pre-landing cut)
    with no criterion marked `needs_human`, disputed, or impossible (`cannot be
    met`), landing is not blocked: the item stays open until its remaining
    criteria are satisfied and evaluated, and the integration owner sends
    explicit feedback to the author naming each unmet criterion;
  - before landing, the changeset was judged as the next rule
    describes, and `readiness` with the new build reported every live
    store ready, or reported `projection_repair_required` with the cutover
    the next rule describes planned for that store.

  The same standing approval applies to Engram and TermAl. A pre-existing
  problem outside the changeset's scope, filed as an independent root with
  provenance, does not block landing.

  Otherwise stop and ask Greg before landing: when a store needs
  migration, any item has zero criteria or a landing eligibility score below
  50% on its newest applicable evaluation, any acceptance criterion is marked
  `needs_human`, is disputed, or cannot be met (even when that item reaches
  `>=50%`), the changeset goes beyond its items' scope, a rebase, force-push or
  history rewrite is needed, or one of the two reviews the review condition
  requires is unavailable and no stand-in under the review condition above has
  reviewed the same frozen tree (an unavailable review is not a clean review);
  under a family split this applies to each family's pair, and a stand-in
  counts only for its own family.
- Candidate commits. So that focused checks, reviews and the
  full gate run on a clean commit, a writable session may commit its change
  on its own feature branch or detached worktree, never on master, and pushed
  only as a test ref under the two test-ref sections in [remote test refs and data sync](test-refs.md). A candidate commit
  is not a landing and grants no other push, install or restart. The final
  full gate runs on a clean checkout of a single
  candidate commit whose parent is the current master. The integration
  owner lands it only by fast-forwarding master to exactly that gated
  commit, when the standing approval's conditions above hold. If master has
  moved, the change is committed afresh as a new candidate whose parent is
  the current master, and gated again. A candidate that fails is superseded
  by a new candidate commit, never amended, rebased or force-pushed. Each
  new candidate is committed on a new branch or a detached HEAD at the
  current master, and the earlier candidate is left as it is. Staged inputs
  remain available for focused correction checks only.
- Greg's word "commit" for a presented changeset also authorizes pushing
  it and installing its build. `readiness` checks only schema
  and policy admission, so first judge the changeset itself. When it
  changes what existing durable rows must hold (a mapped column, a
  reshaped record, retired data, or a durable derived row computed
  differently), it must also teach import that conversion, and every live
  store needs migration export and import
  ([full store migration](../../../../docs/features/full-store-migration.md)),
  whatever readiness reports. When it changes only how a table or search
  index that projection repair rebuilds is derived, treat every live store
  as reporting `projection_repair_required`. Otherwise, run `readiness`
  with the new build on every live store and act on each result. When a
  store is ready, nothing needs stopping: replace the installed binary and
  keep the old one as a backup (a running Windows executable can be
  renamed aside); running processes keep the old build until they
  restart. A store reporting `projection_repair_required` needs every
  consumer still running the old build gone,
  `engram doctor --repair-projections` (or the narrower one-time step the
  changeset documents) run with the new build, and `readiness` with the new build
  reporting every live store ready. Under the standing approval the Merger
  (the integration owner), not the coordinator, may commit and push such a
  changeset and carry out its cutover. Restarting TermAl stays Greg's only
  act, at a moment the coordinators agree, as for any TermAl restart. Only
  when the changeset's new build has been verified to refuse an unconverted
  store without writing to it does the Merger install it immediately before
  that restart, keeping the old one as a backup; otherwise both coordinators
  agree that changeset's cutover plan before it lands. After the restart,
  once no `engram` process started before the install is running, the Merger
  runs that step on every live store. If the agreed restart is put off, the
  Merger reinstalls the old build until the next agreed moment. Until that
  cutover completes, the landing report tells Greg that the installed build
  stays in place, and nothing else builds from that master into the
  installed path. A store reporting
  `different_build_schema` (a durable schema change, or a projection the
  new build no longer declares) needs migration export and import too.
  Repair and migration interrupt sessions, so say so when presenting the
  changeset. Rebase, force-push and history rewrites still need their own
  word.
- Changes to this section, or to any repository instruction or command
  file that grants or limits commit, push, tracker or approval authority,
  land under the standing approval only after (a) both projects'
  coordinators (Engram and TermAl) have
  recorded their concurrence on the exact wording in the item's notes,
  (b) Greg has been sent the exact wording and its consequence before the
  landing, and (c) the final-diff audit that `/review-changes` requires is
  recorded on the item as passed before the landing; an objection
  from Greg, by any route, stops it. An edit that widens agent authority —
  a new act granted, or a condition of this rule loosened — also needs
  Greg's recorded word on that widening, verbatim with its source, by any
  route; recording his words, narrowing, or clarifying needs only (a), (b)
  and (c). No other approval is asked.
- Outside the standing approval's conditions above, the candidate-commits
  bullet, and the test-ref and task-sync data-branch sections
  in [remote test refs and data sync](test-refs.md), a commit or push needs Greg's own
  word, given in the acting session
  or relayed by the designated Assistant (human relay). Which sessions hold
  the designated Assistant or Engram/TermAl Project Coordinator authority
  changes only on Greg's recorded word, and each such entry in the
  `team-roster` project memory must cite that word with its exact source
  (mailbox and sequence, acting-session timestamp, or a prior audited
  authority commit — which counts only for the exact session that commit
  explicitly names); ordinary roster edits cannot transfer commit/push relay
  or coordinator-concurrence authority.
  Before honoring a relayed commit/push word or authority-text concurrence,
  the acting session must verify that cited source in `team-roster` against
  the live session identity.
  A relayed word counts only when the designated Assistant quotes it verbatim
  with its source mailbox and sequence, and it names the change or commit it
  covers; the acting session records that quote on the item. A word relayed
  by any other session never carries a commit or push. The standing approval
  grants no restart, deploy or global-configuration authority; those acts are
  Greg's and need his explicit word.
  A landing under it installs the binary built from the exact gated tree:
  the lander puts it at C:\Users\grzeg\.cargo\bin\engram.exe, renaming the installed
  binary aside as a backup under C:\Users\grzeg\.engram\backups\, and records
  the `build_fingerprint` that `engram readiness --json` reports when run
  with the installed binary.
  The Markdown-only exception changes landing validation, not installation:
  the landing still installs a binary built from the clean committed tree and
  records its `build_fingerprint`.
  The moment of a TermAl restart is the agents' decision: when
  running sessions need a landed fix, the Engram and TermAl coordinators agree
  on a moment when running work can resume, and the TermAl coordinator sends
  Greg, through the designated Assistant (human relay), 'restart now' with the
  build hash and reason.
  Greg performs the restart; no agent stops or starts the TermAl host. Engram
  agents may restart Engram's own processes themselves, but only by a
  supported route: let a TermAl control sidecar go five minutes without
  control requests, so that TermAl reaps it and starts the installed build on
  the next request, or start a new CLI process. Never kill an `engram.exe`
  process, least of all a live `engram mcp` server, which its client may not
  reconnect. An MCP server picks up a new build only when its host session is
  recreated, which for TermAl sessions means a TermAl restart.
  Installing is not deploying: running processes keep their build until they
  restart by the supported routes above; the landing report says whether
  running sessions need the new build, with its build hash and reason.
- Implementers claim their own Engram items and complete them with the
  words; never place work refs in source comments, identifiers,
  documentation prose, or user-facing output.

## Commit messages

Use a short imperative subject naming the concrete change and its purpose or observable effect. It must make sense without opening a hash or tracker item. An optional type/scope prefix or work reference may appear in the subject; a hash, fingerprint, work ref or vague "updates" alone is not a subject. A combined landing describes its actual combined changes. Merge/revert messages identify the change they merge or revert.
Add a body only when it explains a non-obvious reason or constraint. Work references belong in the subject, not the body. Keep gate run ids and validation results on the work item and in its retained evidence; do not require a future gate result in a commit created before that gate.
Commits the Merger pushes under [Test refs for remote runs](test-refs.md#test-refs-for-remote-runs) follow the ordinary commit message format above. The commit id determines the test-ref name.
This rule is prospective: do not amend, rebase or force-push existing history or repeat a review/gate just to change a message. It adds no formatting gate and grants no new Git authority.

## Session end

At session end: run the checks applicable to the changed files, update your
Engram items (`note`, `done`), and report changed files and validation. Commit or
push only on Greg's explicit word or under the standing approval above, or, for
a candidate commit only, under its candidate-commits bullet, or, for a test ref
only, under the test-ref bullets, or, for the data branch only, under the
task-sync data-branch bullet in [remote test refs and data sync](test-refs.md).

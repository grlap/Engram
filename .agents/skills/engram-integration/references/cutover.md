# Store Cutover, Projection Repair, and Migration

Every landing runs section 1 below (`readiness` with the new build on every live store, after judging the changeset itself). Greg's word `"commit"` for a presented changeset authorizes pushing and installing its build ([landing authority](landing-authority.md#authority-and-git)), subject to the cutover rules below. Rebase, force-push, and history rewrites still require explicit authorization, and TermAl restarts remain Greg's own act.

## 1. Judge the changeset before running `readiness`

`readiness` checks only schema and policy admission — first the **Coder** classifies the frozen candidate's `cutover_class` (`none`, `projection_repair`, or `migration_required`), verified by the independent review pair and recorded in the `READY` manifest. The Merger never inspects product code; it mechanically checks that recorded `cutover_class` alongside live `engram readiness` results:

| Change class | Required action |
| --- | --- |
| Changes what existing durable rows must hold (`cutover_class: migration_required`), or `readiness` reports `different_build_schema` | Must teach `migration import` that conversion; every live store requires [full store migration](../../../../docs/features/full-store-migration.md) (stop and ask Greg before landing). |
| Any live store returns another readiness refusal (such as `corrupt_store`, `store_open_refused`, or `project_resolution_failed`) | Stop landing immediately and route to its documented remedy / Greg — never proceed into install or projection repair past an unrecognized or non-repairable refusal. |
| Changes only how a rebuildable table or search index is derived (`cutover_class: projection_repair`), and **every** live store returns `ready` or `projection_repair_required` | Treat **every** live store as requiring projection repair; follow the cutover sequence below across all live stores. |
| Otherwise (`cutover_class: none`), with **every** live store returning `ready` or `projection_repair_required` | If **every** live store reports `ready`, no stop is needed (replace `C:\Users\grzeg\.cargo\bin\engram.exe`, renaming the running Windows binary aside into `C:\Users\grzeg\.engram\backups\`; running processes keep the old build until they restart). If any store reports `projection_repair_required` (including a mixed result where other stores report `ready`), binary installation follows section 2 step 1 and the cutover sequence below runs for **only** the stores reporting `projection_repair_required` without forcing unnecessary repair on stores reporting `ready`. |

## 2. Projection-repair cutover sequence

Under standing approval, the Merger (not the coordinator) may commit, push, and execute a `projection_repair_required` cutover:
1. **Pre-restart install:** Only if the new build is verified to refuse an unconverted store without writing to it may the Merger install it immediately before the agreed TermAl restart (backing up the old binary); otherwise both coordinators agree the cutover plan before landing.
2. **Wait for Greg's TermAl restart:** TermAl restarts remain Greg's own act at a coordinator-agreed moment. If the restart is postponed, reinstall the old binary until the next agreed moment. Until cutover completes, report which installed build stays in place and do not install another build from that `master`.
3. **Repair & verify:** Once no pre-install `engram` process is running, run `<new-engram-exe> --home <store-home> --project-file <project-file> doctor --repair-projections` (or the narrower one-time step documented by the changeset) on each store reporting `projection_repair_required` (every live store for a derivation-only changeset), and confirm `<new-engram-exe> --home <store-home> --project-file <project-file> readiness` reports every live store `ready`.
4. Always disclose in the changeset presentation when repair or migration will interrupt sessions.

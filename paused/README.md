# Work in progress when Oxtrail was paused (2026-12-05)

Everything finished and verified is on `main` (through PR #42). This branch only adds this folder:
one patch per round that was still in work when the project stopped. None of it is verified,
reviewed or merged, and this branch is not meant to be merged.

Each patch is the whole change of one round against the commit in its name. To pick one up, check
out that commit and run `patch -p1 < paused/<name>.patch`. Every patch was checked to re-apply to
its commit. A round that adds a migration gets it generated again on the head it lands on (remove
the patch's migration and snapshot, restore `toasty/history.toml`, then
`toasty migrate generate --name <name>`); the next free number is 0026.

| Patch | Round | State when stopped |
|---|---|---|
| `w7b-part-two-fairness.on-c1f061d` | Fairness of query turns and slots, the portal's message for a busy server, spec 32 | In work; its base is old and needs a replay onto head |
| `w9-slow-statements.on-3530d3f` | Slow statements, and the fixes for the review of PR #33 | Code written and tested by its worker; its base is old and needs a replay onto head |
| `e3-error-occurrences.on-7f1cd6e` | The `error_occurrences` table that makes the error issue list fast | Built, a draft report written; touches the writer; migration to regenerate |
| `r3b-event-days.on-6bc3752` | The `event_days` table for lifecycle and all-events queries | Built; its cost at intake was being measured; migration to regenerate |
| `r4-paths.on-6bc3752` | Paths: `PathsQuery`, path cleaning filters, the portal page, spec 43 | Built; its measurements were running; migration to regenerate |
| `r5-cohorts-server.on-4c51da8` | Cohorts on the server | About 30 minutes in: the model, a migration, first filter work |
| `f3c-flags-portal.on-fc0391f` | The flags portal's per-user test, usage panel, stale marks, a person's flags | About 20 minutes in: components written, not checked |
| `s2c-busy-server.on-fc0391f` | "Busy, try again" on every portal page for a 429 or 503, spec 45 | About 20 minutes in: a shared module and most pages touched, not checked |

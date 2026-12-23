# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: v1 release build — wave 1 merged; wave 2 (budget integrity) next.

Done (develop @ 20c498d, 2026-12-23)
- v1 assessment filed: issues #65–#176 on milestones `v1.0` / `v1.x`, labels P0–P3.
- #179 re-pin to gateway v0.17.0 (closes #65) · #175 v1 scope rulings in
  DECISIONS §12 (#66 closed; leftovers → #176) · #178 org-tree write validation ·
  #180 catalog view privileges · #177 billing cap edit keeps the whole node.
- Supabase CLI 3.x config fix (`[local_smtp]`).

Remaining (P0, build order)
- Wave 2, on v0.17.0: budget period rollover; hold expiry + cancellation-safe
  release; no $0 commits for unpriced calls + seed pricing; prod provider-key
  policy (no env-key fallback); finite default allowance for self-serve orgs;
  prod-viable embed/judge chain (#68).
- Wave 3: member invite (#69) + remove/suspend; device enrollment (#70) and
  device-bound sessions; prod DB cutover runbook (#71).
- Blocked on human input: signed desktop releases (#73: certs, target OSes);
  #176 rulings (d), (g), (h), (i).

Next command
- `gh issue list -R sensei-hq/torii -m v1.0 -l P0 --state open`

Open questions
- Trial allowance amount for self-serve orgs (until set, $0).

Known-broken
- Existing databases need `dbd reconcile` then `dbd -e dev deploy` from
  `database/` before running develop (new run statuses, one-root index).
- The one-root-per-tenant index (#178) fails on a DB with extra roots; local
  runs of `database/tests/analytics.sql` leave 8 `test-unit` roots in the
  platform tenant. Check before applying to any existing DB (query in #178).
- Leftover worktrees: `torii-repin`, `gateway-239-241`, `.claude/worktrees/wf_*`.

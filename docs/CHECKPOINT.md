# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — Phase 0 deps in flight; wave-2 branches unmerged.

Done (develop @ 7bab239 + PR branches, 2026-12-26)
- Plan: docs/plans/v1.0-1.0-plan.md (admin GA + functional desktop 1.0.0,
  signed #73 → 1.0.1, invite-only, deps first). Issues #186–#193 filed;
  #67–#71 milestoned v1.0, #73 → v1.0.1; gateway#256 = v0.18.0 cut.
- torii PR #194: rokkit 1.16.5 + kavach 1.4.0, desktop published deps (#72
  deps half, #187). Local install/check/lint/test green. Kit peer optional
  → #188 closed by evidence.
- gateway PR #257: dependabot #122–#131 cherry-picked (supersedes them).
- Cleanup: merged wf worktrees + torii-repin removed (branches deleted).

Remaining
- Phase 0: merge gateway#257 → cut v0.18.0 → torii re-pin #186 (incl.
  RouterConfig.plane fixes: crates/core/src/config.rs:134,
  apps/desktop/src-tauri/src/gateway.rs:145) → merge torii#194.
- Phase 1: land wave-2 stacks A (rollover→hold→priced) + B (keys→onboarding),
  reconcile priced×onboarding chat.rs/ask.rs (#189/#190/#191).
- Phase 2: #176 rulings, #67→#69 invite, #68 embed/judge, #70 devices,
  #47/#51/#48 agents, #71 DB cutover. Phase 3: CI #151/#74/#75, tag 1.0.0.

Next command
- `gh pr checks 257 -R sensei-hq/gateway` (then torii#194 checks)

Open questions
- #71 destructive prod reset acceptable? #67 email provider/DNS (human).

Known-broken
- Gateway sibling ~/Developer/gateway must stay at v0.17.0 until #186;
  main (#237 plane) breaks torii local builds. Sibling branch
  feat/assistant-auth-modes preserved, bearer rebase non-gating.
- Wave-2 branches never built/tested: period-rollover, hold-expiry,
  priced-commits (locked wf), keys-policy, onboarding, rag (#68).
- Existing DBs need `dbd reconcile` + `dbd -e dev deploy`; one-root index
  (#178) fails on DBs with extra roots (query in #178). Torii DB :55322.
- Builds 34Gi free; never plain `cargo clean` (deletes target symlink);
  `make bump` reclaim does plain clean — re-link after. KAVACH_SESSION_SECRET
  must be set for deployed admin.

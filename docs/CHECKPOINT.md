# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — Phase 1+rag merged; AG-10 (#47) PR open; gateway cut pending macOS CI.

Done (develop @ 1d677cf+, 2026-12-26)
- Merged: #194 deps (rokkit1.16.5/kavach1.4.0) · #195 stack A · #196 stack B+
  reconcile · #197 DECISIONS §13 rulings · #198 rag chains (#68).
  Closed: #176 #187 #188 #189 #190 #191 #68. Wave-2 worktrees/branches removed.
- PR #199 (feat/ag10-gate-authorization): slice1 CoreAuthorizer+principal+boot
  wiring; slice2 authorized decide/answer/signal (refusal journals nothing;
  signal records decider). Full cli suite + clippy green locally.
- Follow-ups filed: #200 tool-confirm gating, #201 approver population.

Remaining
- gateway#257 macOS rerun in_progress → merge → cut v0.18.0 → torii re-pin
  #186 (15 pins + RouterConfig.plane fixes) → sibling to v0.18.0.
- Merge #199 (close #47). Phase 2: #70 devices (next), #67→#69 invite,
  #51/#48 agents, #71 DB cutover. Phase 3: #151/#74/#75, e2e, tag 1.0.0.

Next command
- `gh pr checks 257 -R sensei-hq/gateway; gh pr checks 199 -R sensei-hq/torii`

Open questions
- #71 destructive prod reset acceptable? #67 email provider/DNS (human).

Known-broken
- rust-tests-db flake: heavy_boots connection count under parallel load.
- Gateway sibling at v0.17.0 until #186; main breaks torii local builds.
- dbd local 0.27.10 vs CI pin 0.27.5. DBs need reconcile+deploy after wave-2
  DDL (#178 one-root caveat). Torii DB :55322; scratch ci-a..d on :55499+ may linger.
- Builds ~30Gi free; never plain `cargo clean` (deletes target symlink).

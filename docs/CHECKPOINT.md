# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — Phase 0 torii deps merged; gateway cut + wave-2 PRs open.

Done (develop @ 69b006a, 2026-12-26)
- torii#194 MERGED: rokkit 1.16.5 + kavach 1.4.0, desktop published deps
  (#72 deps half; #187 closed; #188 closed by evidence). All CI green.
- Wave-2 verified locally on scratch DBs: stack A unit87/DB119, stack B
  unit98/DB126, reconciled unit109/DB153 (one hold-sweep flake, green rerun).
- Reconcile semantics: execute_tenant_call inside priced Hold; budget-gate
  unless operator-served (allowance hold bounds); never $0. PRs #195 (stack
  A) + #196 (stack B+reconcile, stacked) open.

Remaining
- Phase 0: gateway#257 green → merge → cut v0.18.0 → torii re-pin #186
  (15 pins + RouterConfig.plane fixes config.rs/gateway.rs) .
- Phase 1: merge #195 then #196 (retarget) as CI allows; cleanup wave-2
  worktrees/branches per landing; DB SQL suite in gates.
- Phase 2: #176 rulings docs, #67→#69 invite, #68 rag branch land, #70
  devices, #47/#51/#48 agents, #71 cutover. Phase 3: #151/#74/#75, tag.

Next command
- `gh pr checks 257 -R sensei-hq/gateway; gh pr checks 195 -R sensei-hq/torii`

Open questions
- #71 destructive prod reset acceptable? #67 email provider/DNS (human).

Known-broken
- Gateway sibling must stay v0.17.0 until #186 (main breaks local builds).
- rust-tests-db flake: heavy_boots_on_one_pools_worth... connection count
  under parallel load (saw 3, want ~1); rerun green. Track under #151/#75.
- dbd local 0.27.10 vs CI pin 0.27.5 (bootstrap DBD_VERSION unset locally).
- Existing DBs need `dbd reconcile` + deploy; one-root index (#178) caveat.
  Torii DB :55322. Builds: keep >10Gi free; never plain `cargo clean`.
  Scratch DB containers torii-ci-a/b/c may remain — remove when done.

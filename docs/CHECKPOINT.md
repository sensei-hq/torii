# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — Phase 3: #209 CI hygiene PR open; e2e web+Tauri green locally.

Done (develop @ post-#208, 2026-12-26)
- Merged: #199 AG-10 (#47) · #202 #70 desktop · #203 gateway re-pin (#186) ·
  #204 invites (#69) · #205 db (#71 partial: dbd-core 0.27.5, db-boot CI,
  runbook, snapshot v001) · #207 gateway DB tests in CI (#75) · #208 dev-patch
  (#74). Closed: #47 #68 #69 #70 #74 #75 #186. Gateway v0.18.0 tagged.
- PR #209 (chore/ci-hygiene-151): frozen lockfile, bun@1.4.3 pin, CodeQL on
  develop; branch protection applied via API (develop protected; main:
  Dependabot phantom removed, real checks required). + desktop e2e seams.
- E2E FIRST GREEN RUNS: admin 21/21 (needs TORII_KEK on gateway + clean
  vault seed), desktop Tauri 13/13 (incl. new devices.spec).

Remaining
- Merge #209 (close #151; e2e/audit required-checks await a CI e2e job).
- #51/#48: scope decision UNANSWERED (detached vs inline-drive vs defer).
- #71 remainder: prod rehearsal (human dump/window); destructive-reset call.
- Phase 3 rest: e2e-in-CI job (#72-rest), #193 BUMP_CARGO ruling (human),
  full gates, tag 1.0.0; signed desktop #73 → 1.0.1.

Next command
- `gh pr view 209` → merge on green; then ask user on #51 scope.

Open questions
- #51/#48 placement (asked, timed out). #71 reset acceptable? #67 email
  provider/DNS (human). #193 crates 0.1.0 exclusion ruling.

Known-broken
- Local :55322 reconcile-to-zero blocked by manual-DDL drift on 3 tables
  (fresh DBs clean). rust-tests-db heavy_boots flake under parallel load.
- Scratch PGs ci-a..e + bootproof remnants on :55499+/:55600 may linger.
- Builds ~35Gi free; never plain `cargo clean` (target symlink). NOTE:
  local builds now need `make dev-patch` for sibling resolution (or build
  against git tags — both work; dev-patch active on this machine).

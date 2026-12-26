# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — Phase 2: #204 invite PR open; #70 closed; gateway 0.18.0 live.

Done (develop @ post-#203, 2026-12-26)
- Merged: #194 deps · #195/#196 stacks · #197 rulings · #198 rag · #199 AG-10
  (#47 closed; #70 server) · #202 #70 desktop keychain enroll (closed #70) ·
  #203 gateway re-pin v0.18.0 (closed #186). Gateway: #257 deps + #258 bump
  merged, tag v0.18.0 pushed, #256 closed; dependabot #122-131 auto-closed.
- PR #204 (feat/member-invites): #69 invite flow — member_invites DDL,
  member.manage RPCs + subset guard, trigger redemption, admin People UI.
  Gateway suite 174 green locally on sibling v0.18.0.

Remaining
- Merge #204 (close #69). #51/#48 agents. #71 DB cutover (destructive-reset
  ruling needed). #67 prod email (human: provider + DNS).
- Phase 3: #151/#74/#75 CI hardening, Playwright e2e web+Tauri green (never
  run end-to-end yet), tag 1.0.0; signed desktop #73 → 1.0.1 (org APPLE_*).

Next command
- `gh pr checks 204` → merge on green; then scope #51/#48.

Open questions
- #71 destructive prod reset acceptable? #67 email provider/DNS (human).
  #193 BUMP_CARGO crates ruling before tagging.

Known-broken
- rust-tests-db flake: heavy_boots connection count under parallel load.
- Existing DBs need `dbd reconcile`+deploy for wave-2 + member_invites DDL.
- dbd local 0.27.10 vs CI pin 0.27.5. Scratch PG ci-a..d on :55499+ may linger.
- Builds ~27Gi free; never plain `cargo clean` (deletes target symlink).

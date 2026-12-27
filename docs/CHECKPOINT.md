# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 final gates — AG-16 + workers + desktop-e2e-in-CI merged.

Done (2026-12-26/27)
- #210 merged: torii-core scheduler_boot extraction; HTTP run API
  (submit-as-caller/events SSE/cancel/HITL/publish, #51); always-on
  per-tenant workers + dual-binary image (#48). #51/#48 closed.
- #211 merged: desktop-e2e CI job green on macos-latest (13/13 Tauri
  specs) and added to develop required checks. #72-rest done.
- #212 draft: release/1.0.0 — make bump v=major to 1.0.0 (VERSION + apps;
  crates/* stay 0.1.0 per #193 documented exclusion) + CHANGELOG.md.
  Local tag v1.0.0 exists on the bump commit, NOT pushed.

Remaining (human-gated, in order)
- #193 ruling confirm (Makefile note on #212) → un-draft #212, merge,
  push tag v1.0.0. Branch is behind develop (#211) — merge develop in.
- #71 prod rehearsal: prod-shaped dump + dbd reconcile; destructive-reset
  acceptability is the open question.
- #67 prod email provider/DNS for real magic links.
- Signed desktop #73 → 1.0.1 (org Apple secrets exist; sensei signing
  workflows are the reference).

Next command
- Human: rule #193 → `gh pr undraft 212` after updating branch.

Known-broken
- shutdown::tests flake under parallel load (passes standalone).
- Local :55322 reconcile-to-zero blocked by manual-DDL drift (fresh DBs clean).
- Builds volume tight (~15Gi); make bump's reclaim deletes the target
  symlink — restore with link-build-dir (happened once, fixed).
- Local dev needs `make dev-patch` for sibling resolution (currently OFF).

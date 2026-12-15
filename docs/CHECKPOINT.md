# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: Phase 0+1 — re-pin torii to gateway v0.16.0 and keep its store contracts.
Branch `chore/repin-gateway-v0.16.0` (worktree `/Users/Jerry/Developer/torii-repin`), PR to `develop`.

Done:
- All 14 sensei-* pins at `tag = "v0.16.0"`; workspace compiles with `[patch]` stripped.
- Store: `check_caps` on append/compact; `pending` + `rejected` in `runs.run_status`;
  `enqueue_pending`, `renew_lease`, `subscribe` (LISTEN/NOTIFY, per-tenant channel).
- `rejected` is terminal everywhere: store allowlist, budget settle, runs-page filters, admin.
- `config push` prompt, fence error and CLI README say what v0.16.0 does: a paused run is
  re-pinned across a generation move; a changed fence base is `rejected`.
- Registry dir: `min_output_tokens` rendered; `OnSemantic` skills refused.

Remaining in this slice: PR CI green, merge to `develop`.
Next slices: (1) execution plane from `Attempt.location` instead of the adapter-name
heuristic (core metering.rs, routes chat.rs + ask.rs; `ChainEntry.plane` set in core config.rs);
(2) #21 CI hardening + PR #62; (3) pin gateway v0.17.0 once cut (has #193 gate auth) → #47, #51.

Next command: `gh pr checks <pr> --watch`, then merge when green.

Verify locally (scratch DB, never the dev DB on 55322):
  docker start torii-repin-db   # supabase/postgres on :55499, schema already applied
  export DATABASE_URL=postgresql://supabase_admin:postgres@localhost:55499/postgres
  CARGO_TARGET_DIR=$PWD/target cargo test --workspace --no-fail-fast

Open questions: none blocking.
Known-broken: none in this branch. Existing databases need `dbd reconcile` (from `database/`)
before this deploys — the enum gained two labels. Local `[patch]` builds follow whatever branch
`../gateway` is on; validate against the tag with the patch stripped, as CI does.
Gateway: PR #236 merged 2026-12-15; `main` is past v0.16.0 (#193–#209, #156) and unreleased.

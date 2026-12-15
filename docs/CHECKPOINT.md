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

- PR #64 (`feat/execution-plane`, stacked on #63): plane from `catalog.routers.router_type`
  and `Attempt.location`; the adapter-name heuristic is gone.

BLOCKED on the user: torii's GitHub Actions do not start (billing: "recent account payments
have failed or your spending limit needs to be increased"), so #63/#64 (and #62) show every
check red in ~2s. Everything CI runs passes locally. Merge needs billing fixed or an explicit
go-ahead to merge on local evidence.

Next slices: (1) merge #63 then #64; (2) #21 CI hardening + PR #62 once Actions run;
(3) cut gateway v0.17.0 (main has #193 gate auth, #156; needs the user's go-ahead to tag),
re-pin, then #47 and #51.

Next command: `gh pr checks 63` (after billing is fixed: `gh run rerun --failed`).

Verify locally (scratch DB, never the dev DB on 55322):
  docker start torii-repin-db   # supabase/postgres on :55499, schema already applied
  export DATABASE_URL=postgresql://supabase_admin:postgres@localhost:55499/postgres
  CARGO_TARGET_DIR=$PWD/target cargo test --workspace --no-fail-fast

Open questions: none blocking.
Known-broken: none in this branch. Existing databases need `dbd reconcile` (from `database/`)
before this deploys — the enum gained two labels. Local `[patch]` builds follow whatever branch
`../gateway` is on; validate against the tag with the patch stripped, as CI does.
Gateway: PR #236 merged 2026-12-15; `main` is past v0.16.0 (#193–#209, #156) and unreleased.
Filed gateway #237 (direct dispatch records cloud) and #238 (no frontmatter for OnSemantic).

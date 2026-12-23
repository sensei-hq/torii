# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: v1 scope rulings (#66, ratified by Jerry 2026-12-23) → re-pin gateway v0.17.0.

Done
- Gateway #239–#241 built and merged; gateway v0.17.0 tagged at 1ca0ca0e
  (2026-12-18, `git ls-remote --tags https://github.com/sensei-hq/gateway v0.17.0`).
- v1 scope rulings recorded in DECISIONS §12: agent runtime v1 minimum
  (#47, agent egress DLP, #51, #48, #52 desktop subset); #50 and the seiki
  editors, advanced RAG, §3c, SAML/SCIM, billing, W5 site, web member console,
  domain-claim join → v1.x; prompt auto-tune → v2; self-serve orgs without BYOK
  get a $0 platform allowance, never a silent fallback to operator env keys.

Remaining
- Re-pin torii from gateway v0.16.0 to v0.17.0, then #47 (gate authorization)
  and #51 (run/agent HTTP API).
- #66 items not ruled here: DLP opt-out (d), desktop OSes and signing keys (g),
  the §10.2 claim that Seiki ships password reset (h), Templates (i); X2 spec, roadmap P13
  and torii-screens README still to match ruling (a).
- PR #62 is stale against develop — rebase it, then #21 CI hardening.
- Dependabot security updates fail on the root `[patch]` to `../gateway`.

Next command
- Re-pin: bump every `tag = "v0.16.0"` to `v0.17.0` in a worktree, stripped `[patch]`.

Open questions
- Trial allowance amount for self-serve orgs (until set, $0).

Known-broken
- Existing databases need `dbd reconcile` from `database/` before deploying
  develop: `runs.run_status` gained `pending` and `rejected`.
- Scratch DB container `torii-repin-db` (:55499), worktrees
  `/Users/Jerry/Developer/torii-repin` and `/Users/Jerry/Developer/gateway-239-241`
  are still present.

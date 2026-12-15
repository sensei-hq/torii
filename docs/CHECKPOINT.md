# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: gateway #239–#241 (top priority, 2026-12-15), coordinated from torii.

Done
- Torii re-pinned to gateway v0.16.0 with the store contracts (PR #63, merged).
- Execution plane from the catalog router type and the engine's record (PR #64, merged).
- sensei-hq/torii is public; Actions run on the public-repo allowance.
- Gateway PR #236 (egress proxy) merged; gateway #237, #238 filed.

In progress
- Gateway #239 structured output / tool_choice, #240 per-caller BYOK key
  injection, #241 per-request cost attribution + caller budget caps.
  Design workflow running against the worktree
  `/Users/Jerry/Developer/gateway-239-241` (detached at gateway main e374e4b).
  Never touch `/Users/Jerry/Developer/gateway` (user's checkout).

Remaining
- Build #239–#241 test-first, one branch per issue, PRs against gateway main.
- Tag gateway v0.17.0 (needs the user's go-ahead), then re-pin torii and do
  torii #47 (gate authorization) and #51 (run/agent HTTP API).
- PR #62 is stale against develop (predates the re-pin; does not compile) —
  rebase it, then #21 CI hardening.
- Dependabot security updates fail on the root `[patch]` to `../gateway`.

Next command
- `gh pr list -R sensei-hq/gateway` once the design workflow returns specs.

Open questions
- None blocking.

Known-broken
- Existing databases need `dbd reconcile` from `database/` before deploying
  develop: `runs.run_status` gained `pending` and `rejected`.
- Scratch DB container `torii-repin-db` (:55499) and worktree
  `/Users/Jerry/Developer/torii-repin` are still present.

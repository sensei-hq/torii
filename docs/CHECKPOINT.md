# docs/CHECKPOINT.md — current state (overwrite per commit, <40 lines)

Slice: 1.0.0 build — AG-16 full boot-refactor on PR #210 (CI running).

Done (branch feat/ag16-http-runs, 2026-12-26)
- Slice 1: torii-core::scheduler_boot owns executor+scheduler assembly;
  CLI boot::heavy delegates (env policy/registry validation stay). CLI
  suite unchanged green; new core builder tests.
- Slice 2 (#51): POST /v1/agents/run (caller-issued, charged: admit →
  priced refusal → drive → settle), GET status, SSE journal-tail events,
  cancel (settles), decide/signal/answer (engine authorized answers +
  force-wake + tick), POST /rpc/registry/publish (chain.write).
  Done-when DB test green: pause → stranger 403 (nothing journaled) →
  issuer completes → SSE carries GateDecided+RunCompleted.
- Slice 3 (#48): dual-binary Docker image (TORII_PROCESS=worker),
  fly.worker.toml per-tenant always-on, gateway min_machines_running=1,
  docs/ops/workers.md. Proven: local worker tick completes a decided run;
  docker image entrypoint selects worker mode.
- DECISIONS §12(a) + X2 spec implementation notes amended.

Remaining
- Merge #210 (close #51 #48). e2e-in-CI job (#72-rest). #71 prod rehearsal
  (human). #67 email (human). #193 BUMP_CARGO ruling (human). Tag 1.0.0;
  signed desktop #73 → 1.0.1.

Next command
- `gh pr checks 210 --watch` → merge on green, close #51/#48.

Open questions
- #71 destructive prod reset acceptable? #67 provider/DNS (human).
  #193 crates 0.1.0 exclusion ruling before tagging.

Known-broken
- shutdown::tests flake under parallel load (passes standalone; same
  family as rust-tests-db heavy_boots flake).
- Local :55322 reconcile-to-zero blocked by manual-DDL drift (fresh DBs clean).
- Builds ~15Gi free (tight); never plain `cargo clean` (target symlink).
  Local dev needs `make dev-patch` for sibling resolution (currently OFF).

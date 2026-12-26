# Changelog

All notable changes to Torii are documented here. Versions follow the product
version in `VERSION` (internal `crates/*` libraries are versioned by git tag
only — see torii#193).

## 1.0.0 — 2026-12-26

Functional 1.0: admin GA (invite-only) with a working desktop client.

### Added

- **Agent runtime over HTTP (AG-16, #51/#48):** `POST /v1/agents/run` submits
  orchestrator graphs as the caller (issued and charged to the caller's
  budget headroom), `GET /v1/agents/run/{id}` + SSE `/events` journal tail,
  `POST .../cancel`, HITL `decide`/`signal`/`answer` under #47 authorization
  (approver list or issuer; the engine refuses before journaling), and
  `POST /rpc/registry/publish` (chain.write). Executor assembly is shared
  with the CLI via `torii_core::scheduler_boot`, retiring X2's own design.
- **Always-on workers (#48):** per-tenant `torii worker serve` Fly apps
  (`fly.worker.toml`, same dual-binary image via `TORII_PROCESS=worker`);
  the gateway app never scales to zero (`min_machines_running = 1`).
- **Gate authorization (#47, gateway v0.17.0):** identity resolution to
  engine principals; answered gates and autonomous runs are refusing for
  unknown callers in both CLI and HTTP paths.
- **Reproducible DB provisioning:** the gateway boots an empty database to
  a seeded, healthy state via dbd-core (CI-proven, `dbd reconcile` runbook
  for production-shaped rehearsals).
- **Desktop:** functional Tauri client (local-first inference, keychain
  device keys, in-memory test keystore under the e2e feature); signed
  builds follow in 1.0.1 (#73).
- **CI:** fmt/clippy -D warnings, workspace + DB-backed test suites,
  desktop Tauri Playwright e2e on macOS, local-vs-tagged dependency proof
  gate (`make dev-patch`, opt-in).

### Changed

- Dependency policy: gateway-org crates resolve from git tags by default
  (one pinned version per repo); sibling-checkout resolution is opt-in
  local dev only (#74).
- Invite-only access for 1.0: self-serve org creation is gated by the
  operator allowance setting; member invites by email token.

### Fixed

- Empty-database boot: DDL identifier bug in the invites table.
- RLS coverage for device enrollment nonces.
- Vault/KEK handling in local development (fail-closed misconfiguration).

# Workers (AG-11, torii#48)

Runs are driven by `torii worker serve` — a process that ticks the scheduler
store and executes due wakes. The gateway ticks in-process after an HTTP
answer, but deadline wakes, retries, and runs submitted detached still need
a worker that is simply *always on*: `fly.toml`'s API app never scales to
zero (`min_machines_running = 1`), and each tenant gets a worker app.

## Deploy one worker per tenant

The worker boots for exactly one tenant (`TORII_TENANT`), so one Fly app per
tenant, from the same image as the API (`TORII_PROCESS=worker` switches the
entrypoint to `torii worker serve`):

```bash
fly apps create torii-worker-<tenant-slug>
fly deploy -c fly.worker.toml -a torii-worker-<tenant-slug>   # after setting TORII_TENANT in the file copy for this app
fly secrets set -a torii-worker-<tenant-slug> \
  DATABASE_URL=... TORII_FENCE_VERSION=<same value as the API>
```

Required env: `DATABASE_URL` (secret), `TORII_TENANT` (tenant id or slug —
in `fly.worker.toml` `[env]`, per-app), `TORII_FENCE_VERSION` (secret; must
match the gateway's — a fence mismatch refuses drives loudly).
`TORII_USER` is optional: unset, worker-driven resumes keep the issuer
journaled at submit time.

## Verify

```bash
fly logs -a torii-worker-<tenant-slug>   # "tick complete: N run(s) woken" per interval
fly status -a torii-worker-<tenant-slug> # 1 machine running (no http_service ⇒ no auto-stop)
```

Local smoke (any tenant with a pushed registry):

```bash
TORII_TENANT=<id> TORII_USER=<profile-id> TORII_FENCE_VERSION=<fence> \
DATABASE_URL=... torii worker serve --once   # one tick, then exit
```

## Notes

- The worker holds no HTTP surface and no secrets beyond the DB URL; runs
  it drives are charged to their journaled issuer's headroom at submit
  time, settled by the same `RunCharges` fold the gateway uses.
- Graceful shutdown: SIGTERM drains the in-flight tick
  (`kill_signal = 'SIGTERM'`, `kill_timeout = '30s'` in `fly.worker.toml`).
- Scaling is per-tenant machines, not replicas: the scheduler store's
  leases make a second tick safe, but one worker per tenant is the
  operating shape until a multi-tenant worker is built.

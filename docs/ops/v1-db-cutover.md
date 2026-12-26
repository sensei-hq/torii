# v1 DB cutover runbook (#71)

Prod still runs the August schema on a database that predates the §D moves.
This runbook brings it to the v1.0.0 schema in place — no destructive reset —
and proves the fresh-deploy path (`db-boot` CI job) keeps working.

## Concepts

- `database/` is the source of truth, applied with `dbd` (CLI pinned in
  `.github/workflows/coverage.yml` as `DBD_VERSION`, currently 0.27.5;
  `cargo install dbd-cli --version 0.27.5 --locked`). The gateway embeds the
  same deploy path via the matching `dbd-core` git tag and self-provisions
  an *empty* database on boot when `TORII_DB_SCHEMA_SOURCE` is set — schema
  *changes* to an existing database are applied out of band with `dbd`
  (see below), never on every boot.
- `dbd reconcile` is additive (CREATE/ALTER). Destructive changes need
  `--allow-destructive` and are **never** part of this runbook without a
  separate, explicitly approved step.

## Pre-steps (do not skip)

1. **Backup.** Take a `pg_dump` of prod and verify it restores:
   ```bash
   pg_dump "$PROD_DATABASE_URL" -Fc -f "torii-prod-pre-v1-$(date +%F).dump"
   pg_restore --list "torii-prod-pre-v1-$(date +%F).dump" | head
   ```
2. **Pin the tool.** `dbd --version` must print `dbd 0.27.5`.
3. **Maintenance window.** Reconcile takes locks; run it when writes are low
   or the gateway is paused. It is additive and resumable — re-running the
   dry-run is always safe.

## Rehearsal (required before prod)

On a scratch Supabase loaded with a prod-shaped dump
(`pg_restore` into the scratch instance), from `database/`:

```bash
dbd -e dev reconcile --dry-run   # preview CREATE/ALTER; expect only additive changes
dbd -e dev reconcile             # apply
dbd -e dev deploy                # seeds + RLS policies on the reconciled schema
dbd -e dev reconcile --dry-run   # must report: Already in sync
```

Then run the DB suites against the rehearsal database
(`bash database/tests/run.sh`) and boot the gateway against it:
`/health` must return 200 with no provisioning errors in the log.

## Prod cutover

Same commands against prod, in order, during the window:

```bash
cd database
dbd -e prod reconcile --dry-run
dbd -e prod reconcile
dbd -e prod deploy
dbd -e prod reconcile --dry-run   # Already in sync
```

## Verification queries

```sql
select count(*) from catalog.routers;                    -- seeded catalog (> 0)
select count(*) from information_schema.tables
 where table_schema = 'core' and table_name = 'member_invites';  -- 1
select count(*) from pg_policies
 where schemaname = 'core' and tablename = 'member_invites';     -- >= 1 (RLS policy)
```

## Rollback

Reconcile is additive, so rollback is: `pg_restore` the pre-step dump into a
fresh instance, repoint `DATABASE_URL`, and redeploy the previous gateway
image. There is no down-migration; additive objects left behind are inert.

## Fresh-deploy proof

`.github/workflows/coverage.yml` job `db-boot` boots the gateway against an
empty `supabase/postgres` service with `TORII_DB_SCHEMA_SOURCE` pointing at
the checked-out `database/` and requires `/health` 200 plus a seeded
catalog. A lone supabase/postgres image lacks `auth.jwt()` (GoTrue creates
it in a full stack); the job applies `database/ci/gotrue-auth-jwt.sql`
first, exactly like `database/ci/bootstrap.sh`. A plain `postgres` image
cannot hold the schema (pgvector, Supabase roles/schemas) — do not
substitute one.

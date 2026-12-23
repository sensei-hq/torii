# services/gateway — C1 central gateway service

Rust/Axum service wrapping the `gateway` engine crate. The sole authority for cloud (BYOK) inference:
validates a Supabase JWT, assembles routing config from Postgres, injects provider keys, runs the
engine, and persists every call. (Module: [`docs/modules/C1-gateway-service.md`](../../docs/modules/C1-gateway-service.md).)

## What it does

1. **Boot** — connect a `sqlx` Postgres pool → `torii_core::load_gateway_config(pool)` (the shared data layer the CLI uses too) builds a `GatewayConfig`
   from `catalog.routers` / `catalog.models` / `catalog.model_endpoints` / `catalog.chains` +
   `catalog.chain_models` (the platform tenant's) →
   `Gateway::new(config, adapters, breaker)` with the cloud adapters + (if Ollama is up) the local
   `ollama` adapter → `refresh_router_keys(env)` injects operator provider keys, only for the
   routers the operator allows (see [Provider credentials](#provider-credentials)).
2. **Auth** — a tower middleware validates the JWT against the Supabase **JWKS**
   (`$PUBLIC_SUPABASE_URL/auth/v1/.well-known/jwks.json`, RS256/ES256) and extracts `tenant_id` / `role`
   claims. HS256 fallback if `SUPABASE_JWT_SECRET` is set. `/v1/*` is gated; `/health` is open.
3. **Serve** — `POST /v1/chat` builds an `InferenceRequest`, runs `gateway.execute()`, and persists the
   call to `public.inference_calls` (tenant-scoped via the JWT claim). `/v1/chat/stream` is SSE (chunk +
   done — the engine exposes `execute()`, not a token stream). `GET /v1/status` / `GET /v1/whoami`.

## Run (local dev)

```bash
# env (values are git-ignored; the local Supabase DB is postgres:postgres@127.0.0.1:54322)
export DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:54322/postgres
export PUBLIC_SUPABASE_URL=http://127.0.0.1:54321
export ANTHROPIC_API_KEY=... OPENAI_API_KEY=...        # operator keys, per router.api_key_env_var
export TORII_OPERATOR_KEY_ROUTERS='*'                   # dev opt-in: let them serve every tenant
# optional: export SUPABASE_JWT_SECRET=...             # enables the HS256 fallback

cargo run -p torii-gateway                              # listens on 127.0.0.1:8787
curl -s localhost:8787/health                           # {"status":"ok"}
```

Config comes from the seeded DB (`dbd apply && dbd import` from `database/`). `GET /v1/status` (authed)
shows the assembled routers/models/adapters.

## Provider credentials

A tenant's call is served on the tenant's **own** provider credential (BYOK, F3 vault — connected in
Connections), on a router that needs no key (e.g. local `ollama`), or on the **operator's** env key
(`router.api_key_env_var`) only for routers named in `TORII_OPERATOR_KEY_ROUTERS`:

| `TORII_OPERATOR_KEY_ROUTERS` | Operator env keys serve tenants on |
|---|---|
| unset / empty (default, production) | no router |
| `anthropic,openai` | the named routers |
| `*` (dev opt-in) | every router |

Routers outside the allowance have their `api_key_env` cleared at boot and are excluded per request
for tenants without a credential of their own, so no call reaches them on an operator key. When no
router is left, `/v1/chat`, `/v1/chat/stream`, `/v1/ask` and the tool loop answer
`403 {"code":"provider_not_connected"}` (DECISIONS §12 (c)). The boot log reports the allowance and how
many key-requiring routers have an operator key (`keys: operator-key allowance: none; 0/N …`). Each
call's stored trace records whose credential served every attempt (`credential_source`: `caller` or
`operator`), never the value. The C6 judge (`POST /v1/judge` and the auto-judge) is a tenant call
like `/v1/chat`: it runs on the tenant's own credentials and within its platform allowance. RAG
embeddings carry no tenant to charge, so they are never served on an operator key: every router the
allowance covers is excluded from them (point `TORII_EMBED_CHAIN` at a keyless router).

### Platform allowance

On a router the allowance covers, the operator's key serves a tenant only within the tenant's
**platform allowance** (`governance.platform_allowances`, USD): before the call, its worst-case
estimate is reserved against `amount - spent - reserved` in one conditional UPDATE; if that does not
cover it, the operator-key routers are excluded from the call, and a call left with nothing to serve
it answers `403 {"code":"platform_allowance_exhausted"}`. After the call the hold settles with the
cost the operator key actually served (a call on the tenant's own key or a keyless router charges
nothing); an operator-served call whose cost is unknown (an unpriced model, or no usage reported)
is charged the whole hold. A call abandoned before it settles (the client disconnects) settles on
drop and is charged the whole hold, since the provider may already have served it. A tenant with no
allowance row reads as $0.

The operator (a member of the platform tenant holding `budget.write`) reads and sets a tenant's
allowance with `POST /rpc/platform/allowances/get` `{tenant_id}` (amount, spent, reserved, remaining)
and `POST /rpc/platform/allowances/set` `{tenant_id, amount, release_holds?}`; each change is audited
in the tenant as `platform.allowance.set` with the new and previous amounts. `release_holds: true`
sets `reserved` to 0, for holds left by a gateway that stopped mid-call (holds do not expire on their
own); the amount released is in the audit row. Anyone else gets 403.

A call refused for want of a usable provider (`provider_not_connected`,
`platform_allowance_exhausted`, `credential_service_unavailable`) is recorded in the tenant's audit
log as `inference.refused`, with the code as `data.code`.

### New self-serve orgs

`POST /rpc/orgs/create` seeds a new org with two operator settings, both $0 when unset (an invalid
value is logged and read as $0):

| Setting | Seeds |
|---|---|
| `TORII_NEW_ORG_ROOT_CAP_USD` | the root budget's **finite** hard cap (never uncapped); the owner raises it in Budgets |
| `TORII_TRIAL_ALLOWANCE_USD` | the org's platform allowance (the trial amount) |

With the defaults, a new org without a provider of its own makes no paid call: the first answer is
`402 budget_exceeded` until the owner gives the root budget room, then `403 provider_not_connected`
(or `platform_allowance_exhausted` where operator keys are allowed) until a provider is connected.
The boot log reports both (`new orgs: root budget $…, platform allowance $…`).

When a tenant's credentials cannot be used — the vault fails to read or decrypt them, or BYOK is off on
the instance because no KEK resolved at boot — a call that would otherwise be refused answers
`503 {"code":"credential_service_unavailable"}` instead, since connecting a provider would not help.

A provider limit reported on a tenant's own credential (a 401, exhausted credits, a rate limit on that
key) stays with that credential: after the call, the endpoint lockout its failed attempts left is
cleared, so the endpoint keeps serving other tenants (`keys::execute_for_tenant`).

**Running more than one machine.** The decrypted-credential cache is per process, and a credential
write (connect / rotate / revoke in Connections) invalidates it only on the machine that served the
write. A tenant with no credentials yet is never cached as such, so its first connected provider is
used everywhere on the next call. Once a tenant has credentials cached on a machine, a later change
to them — another provider added, a key rotated or revoked — reaches that machine only after a
restart. Until the cache is invalidated across instances, deploy the gateway as a single machine
(Fly: one machine in the app) or restart machines after credential changes.

## Verified end-to-end

A JWT-bearing `POST /v1/chat` with `chain:"local"` routes to on-device **Ollama** and returns a real
`$0` answer, persisted to `inference_calls` with the token's `tenant_id`:

```json
{"content":"hello","model":"llama3.2","cost_usd":0.0,"input_tokens":24,"output_tokens":2}
```

(The `local` chain's `ollama/llama3.2` step carries `router_model_id=gemma4:latest`, so the actual run
is gemma4; `model` is the chain candidate's config name.)

## Analytics (O2 · P12)

Read-only, tenant-scoped dashboards over the **one** `inference_calls` ledger (+ `quality_signals`,
catalog, budget tree) — no hot-path write, no second cost table. Endpoints (all under the auth'd `/v1`):

| Endpoint | Returns |
|---|---|
| `GET /v1/analytics/overview` | stat row: spend/calls/fallbacks today, latency avg+p95, blended cost/call 14d + delta, savings 14d |
| `GET /v1/analytics/cost-trend?window=&bucket=day` | blended cost/call series + period delta |
| `GET /v1/analytics/model-mix?window=` | per-model calls / share % / cost / savings |
| `GET /v1/analytics/plane-split?window=&scope_node_id=` | **local-vs-cloud savings** (the headline claim) |
| `GET /v1/analytics/spend?group_by=org\|dept\|team\|user\|model\|provider\|capability&window=&scope_node_id=` | per-scope spend, grouped with **no recursive CTE** (GH-5 denormalized columns) |
| `GET /v1/analytics/quality?window=` | grounding / judge / guardrail-hit / redaction-hit / rating aggregates |
| `GET /v1/analytics/export?report=&format=csv\|json` | **aggregated** rollups only (raw-row/SIEM export is O1) |
| `GET /v1/analytics/metrics[?key=]` | the versioned metric descriptor (`unit`/`source` per key); unknown `key` → `422` |

- **Two read paths.** `spend` + `plane-split` read the ledger on the fly (they need the GH-5
  denormalized attribution columns + the per-call cloud-equivalent baseline); the other panels read the
  **live rollup tables** (`analytics_usage_daily` / `analytics_quality_daily`, kept current by the A2
  `AFTER INSERT` triggers on `inference_calls` + `quality_signals`).
- **Rollups are a reconstructable cache, never a source of truth.** `analytics_rollup_reconcile(tenant, day)`
  recomputes a day from the immutable ledger alone (re-pricing savings, computing p95); zeroing the
  rollups and reconciling reproduces identical figures. Drift beyond tolerance emits an
  `analytics.reconciled` audit row (O1). `analytics_refresh_mviews()` refreshes the two MVs CONCURRENTLY
  (on-demand today; `pg_cron` ~60s schedule is a deferred operational step — see below).
- **Savings baseline** (`analytics_cloud_equiv`) prices a local call at the **cheapest priced cloud step**
  in its chain (conservative floor); local-only chains and unpriced counterfactuals are surfaced, never guessed.
- **Scope authz.** Own-subtree reads need no capability; tenant-wide / cross-subtree (or a `scope_node_id`
  outside the caller's subtree) requires **`audit.read`** → else `403 capability_required`. The caller's
  scope is their personal budget leaf (no org-root fallback). MVs carry no RLS → never granted to clients.

Tests: `database/tests/analytics.sql` (rollup/savings/reconcile) + `authz.sql` §12 (tenant isolation);
`cargo test -p torii-gateway --bin torii-gateway -- --include-ignored analytics` (builders, P12 gate,
scope authz, descriptor, no-secret-surface).

## Deferred / follow-ups

- **Analytics MV schedule** — `pg_cron` is available but not enabled on the local stack, so the ~60s
  `analytics_refresh_mviews()` / periodic `analytics_rollup_reconcile()` schedule isn't running yet;
  refresh is on-demand. Enable `pg_cron` (or wire the scheduled-job runner) in the deploy env.

- **Cloud provider seed audit** — several seeded `api_model_id`s were placeholders and some `api_base_url`s
  wrong (e.g. the ollama base doubled `/v1`). The local (ollama→gemma) path is corrected + verified; the
  cloud routers still need a full audit of real provider model ids / base URLs.
- **Provider billing** — the available **Anthropic** key has no credit balance (confirmed by a direct API
  call), so cloud answers need a funded account or key. The local Ollama path is $0.
- **SSE** — chunk+done, not token-streaming (engine limitation).
- **Deploy** — local `cargo run` only; container / Cloudflare `api.` is later.

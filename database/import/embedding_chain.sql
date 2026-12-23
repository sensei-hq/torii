-- C5: seed the embedding chains so Gateway::execute(TextEmbed, chain=<TORII_EMBED_CHAIN>) resolves.
-- Two operator-selectable chains, each ONE model emitting 1024 dims (= document_embeddings
-- vector(1024)); the gateway checks the selected chain at boot (rag::embed::check_embed_chain):
--   * embedding         → Ollama mxbai-embed-large (local, $0) — the dev default.
--   * embedding-hosted  → mistral-embed via OpenRouter (cloud, priced) — production, which runs no
--                          Ollama. Selected by TORII_EMBED_CHAIN=embedding-hosted (fly.toml).
-- One model per chain on purpose: two models embed into two vector spaces, so a fallback between
-- them would index or query with incomparable vectors. Switching an existing corpus to another
-- chain's model means re-ingesting it (documents record the model in embedding_model).
-- `output_dim` on the embedding capability row is what the model emits as served — the boot check
-- reads it. `max_batch_inputs` / `max_batch_tokens` on the same row cap one embedding request
-- (texts, and tokens counted at the worst case of one per byte); a document's chunks are sent in
-- batches within them, and a model without them gets the gateway's fallbacks.
-- No-hardcoded-ops: models, endpoints, prices and limits live here, never in code.
-- Idempotent (WHERE NOT EXISTS) — applied via dbd import `after:` and safe to run standalone.
set search_path to public, config, extensions;

-- 1. the embedding models (provider_id nullable — the router serves them; the maker is metadata).
insert into catalog.models
  (name, version, full_name, display_name, description, context_window, license_type, config, modified_by)
select 'mxbai-embed-large', '1', 'mxbai-embed-large', 'mxbai-embed-large (1024d)',
       'Mixedbread 1024-dim text embedding, served in-process/local via Ollama', 512, 'Apache-2.0',
       '{}'::jsonb, 'seed:c5'
where not exists (select 1 from catalog.models where full_name = 'mxbai-embed-large');

insert into catalog.models
  (name, version, full_name, display_name, description, context_window, license_type, config, modified_by)
select 'mistral-embed', '2312', 'mistral-embed', 'Mistral Embed (1024d)',
       'Mistral 1024-dim text embedding, served hosted via OpenRouter', 8192, 'Commercial',
       '{}'::jsonb, 'seed:c5'
where not exists (select 1 from catalog.models where full_name = 'mistral-embed');

-- 2. capability links: these models do embedding, at 1024 output dims.
insert into catalog.model_capabilities (model_id, capability_id, capability_details, supported, modified_by)
select m.id, c.id, '{"output_dim": 1024}'::jsonb, true, 'seed:c5'
from catalog.models m, catalog.capability_types c
where m.full_name in ('mxbai-embed-large', 'mistral-embed') and c.name = 'embedding'
  and not exists (
    select 1 from catalog.model_capabilities mc where mc.model_id = m.id and mc.capability_id = c.id);

-- A capability row seeded before output_dim existed gets it (never overwrites an operator's value).
update catalog.model_capabilities mc
   set capability_details = coalesce(mc.capability_details, '{}'::jsonb) || '{"output_dim": 1024}'::jsonb,
       modified_by = 'seed:c5'
  from catalog.models m, catalog.capability_types c
 where mc.model_id = m.id and mc.capability_id = c.id
   and m.full_name in ('mxbai-embed-large', 'mistral-embed') and c.name = 'embedding'
   and not coalesce(mc.capability_details, '{}'::jsonb) ? 'output_dim';

-- Hosted Mistral refuses a request over ~16k tokens in all ("too many tokens overall, split into
-- more batches"). Added only where absent, so an operator's own limits are never overwritten.
update catalog.model_capabilities mc
   set capability_details = '{"max_batch_inputs": 128, "max_batch_tokens": 16000}'::jsonb
                            || coalesce(mc.capability_details, '{}'::jsonb),
       modified_by = 'seed:c5'
  from catalog.models m, catalog.capability_types c
 where mc.model_id = m.id and mc.capability_id = c.id
   and m.full_name = 'mistral-embed' and c.name = 'embedding'
   and not (coalesce(mc.capability_details, '{}'::jsonb) ?| array['max_batch_inputs', 'max_batch_tokens']);

-- 3. endpoints: the ollama router's OpenAI-compat /v1/embeddings, and OpenRouter's.
insert into catalog.model_endpoints
  (model_id, router_id, capability_id, region, endpoint_url, router_model_id, priority,
   is_active, is_default, local_capable, supports_streaming, modified_by)
select m.id, r.id, c.id, 'local', 'http://localhost:11434/v1/embeddings', 'mxbai-embed-large', 10,
       true, true, false, false, 'seed:c5'
from catalog.models m, catalog.routers r, catalog.capability_types c
where m.full_name = 'mxbai-embed-large' and r.name = 'ollama' and c.name = 'embedding'
  and not exists (
    select 1 from catalog.model_endpoints e
    where e.model_id = m.id and e.router_id = r.id and e.capability_id = c.id);

-- $0.10 per 1M input tokens (OpenRouter list price for mistralai/mistral-embed-2312).
insert into catalog.model_endpoints
  (model_id, router_id, capability_id, region, endpoint_url, router_model_id, priority,
   cost_per_input_token, cost_per_output_token,
   is_active, is_default, local_capable, supports_streaming, modified_by)
select m.id, r.id, c.id, 'global', 'https://openrouter.ai/api/v1/embeddings',
       'mistralai/mistral-embed-2312', 10, 0.0000001, 0,
       true, true, false, false, 'seed:c5'
from catalog.models m, catalog.routers r, catalog.capability_types c
where m.full_name = 'mistral-embed' and r.name = 'openrouter' and c.name = 'embedding'
  and not exists (
    select 1 from catalog.model_endpoints e
    where e.model_id = m.id and e.router_id = r.id and e.capability_id = c.id);

-- 4. the platform-tenant chains.
insert into catalog.chains
  (tenant_id, name, capability_id, max_fallback_attempts, is_active, priority, description, modified_by)
select '00000000-0000-0000-0000-000000000000', v.name, c.id, 3, true, 1, v.description, 'seed:c5'
from catalog.capability_types c,
     (values ('embedding', 'C5 embedding chain — Ollama mxbai-embed-large (1024d), local'),
             ('embedding-hosted', 'C5 embedding chain — mistral-embed via OpenRouter (1024d), hosted'))
       as v(name, description)
where c.name = 'embedding'
  and not exists (
    select 1 from catalog.chains
    where tenant_id = '00000000-0000-0000-0000-000000000000' and name = v.name);

-- 5. bind each chain's one model.
insert into catalog.chain_models
  (tenant_id, fallback_chain_id, router_id, model_id, sequence_order, is_active, plane, modified_by)
select '00000000-0000-0000-0000-000000000000', fc.id, r.id, m.id, 1, true,
       v.plane::core.execution_location, 'seed:c5'
from (values ('embedding', 'ollama', 'mxbai-embed-large', 'local'),
             ('embedding-hosted', 'openrouter', 'mistral-embed', 'cloud'))
       as v(chain, router, model, plane)
join catalog.chains fc
  on fc.tenant_id = '00000000-0000-0000-0000-000000000000' and fc.name = v.chain
join catalog.routers r on r.name = v.router
join catalog.models m on m.full_name = v.model
where not exists (
    select 1 from catalog.chain_models fcm
    where fcm.fallback_chain_id = fc.id and fcm.model_id = m.id);

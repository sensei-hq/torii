-- C2/C3 — the seeded catalog prices every paid cloud endpoint it can route to.
--
-- WHY THIS TEST EXISTS: a budget cap can only bind on a call whose price is known. The
-- config loader hands an all-zero cloud price to the engine as "no pricing" (unpriced is
-- unknown, never free), and the hot path refuses such a model before dispatch — so a paid
-- cloud endpoint seeded at $0 is a model nobody can use, and a free one must say so
-- explicitly (`catalog.models.cost_band = 'free'`). Local-plane endpoints run on the
-- caller's own hardware and stay at $0.
\set ON_ERROR_STOP on
\echo '== catalog pricing: every active paid cloud endpoint carries a price =='

-- ─────────────────────────────────────────────────────────────────────────
-- P1 — an active cloud endpoint of a live model has a non-zero price component
--      (per input token, per output token, per request, per image or per second),
--      unless its model is declared free.
-- ─────────────────────────────────────────────────────────────────────────
do $$
declare
  offenders text;
begin
  select string_agg(r.name || ':' || coalesce(me.router_model_id, m.full_name), ', '
                    order by r.name, m.full_name)
    into offenders
    from catalog.model_endpoints me
    join catalog.routers r on r.id = me.router_id
    join catalog.models  m on m.id = me.model_id
   where me.is_active
     and m.deprecated_on is null
     and r.router_type <> 'local'
     and m.cost_band is distinct from 'free'
     and coalesce(me.cost_per_input_token, 0) = 0
     and coalesce(me.cost_per_output_token, 0) = 0
     and coalesce(me.cost_per_request, 0) = 0
     and coalesce(me.cost_per_image, 0) = 0
     and coalesce(me.cost_per_second, 0) = 0;
  if offenders is not null then
    raise exception 'FAIL: active cloud endpoints priced at $0 and not declared free: %', offenders;
  end if;
  raise notice 'PASSED P1: every active paid cloud endpoint carries a price';
end $$;

-- ─────────────────────────────────────────────────────────────────────────
-- P2 — provider model ids the providers have retired are not routed to.
-- ─────────────────────────────────────────────────────────────────────────
do $$
declare
  offenders text;
begin
  select string_agg(r.name || ':' || me.router_model_id, ', ' order by r.name, me.router_model_id)
    into offenders
    from catalog.model_endpoints me
    join catalog.routers r on r.id = me.router_id
    join catalog.models  m on m.id = me.model_id
   where me.is_active
     and m.deprecated_on is null
     and me.router_model_id in (
           'gpt-4-0614', 'gpt-4-vision-preview', 'code-davinci-002',
           'claude-3-opus-20240229', 'claude-3-5-sonnet-20241022', 'claude-3-5-haiku-20241022',
           'anthropic.claude-3-sonnet-20240229-v1:0', 'meta-llama/llama-2-70b-chat');
  if offenders is not null then
    raise exception 'FAIL: active endpoints route to retired provider models: %', offenders;
  end if;
  raise notice 'PASSED P2: no active endpoint routes to a retired provider model';
end $$;

-- ─────────────────────────────────────────────────────────────────────────
-- P3 — every concrete chain step names a live model with an active endpoint on the
--      step's router: retiring a model never leaves a chain routing to nothing.
-- ─────────────────────────────────────────────────────────────────────────
do $$
declare
  offenders text;
begin
  select string_agg(c.name || '→' || r.name || ':' || m.full_name, ', '
                    order by c.name, cm.sequence_order)
    into offenders
    from catalog.chain_models cm
    join catalog.chains  c on c.tenant_id = cm.tenant_id and c.id = cm.fallback_chain_id
    join catalog.routers r on r.id = cm.router_id
    join catalog.models  m on m.id = cm.model_id
   where cm.is_active
     and c.is_active
     and (m.deprecated_on is not null
          or not exists (select 1 from catalog.model_endpoints me
                          where me.model_id = cm.model_id
                            and me.router_id = cm.router_id
                            and me.is_active));
  if offenders is not null then
    raise exception 'FAIL: chain steps name a retired model or one with no active endpoint: %', offenders;
  end if;
  raise notice 'PASSED P3: every chain step routes to a live, active endpoint';
end $$;

\echo '== catalog pricing: PASSED =='

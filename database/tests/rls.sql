-- F1 RLS test harness — run after `dbd apply && dbd import && dbd policies`.
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f tests/rls.sql   (or: tests/run.sh)
-- Any failed assertion raises an exception → non-zero exit (CI-friendly).
\set ON_ERROR_STOP on

\echo '== 1. RLS coverage: every tenant table has RLS enabled (+ a policy, except deny-all secrets) =='
do $$
declare
  bad text;
begin
  select string_agg(t.schemaname || '.' || t.tablename, ', ')
    into bad
  from (
    select n.nspname as schemaname, c.relname as tablename, c.oid, c.relrowsecurity
    from pg_class c
    join pg_namespace n on n.oid = c.relnamespace
    where c.relkind = 'r'
      and n.nspname in ('core', 'public', 'audit', 'device', 'catalog', 'keyvault', 'governance', 'metering',
                        'registry', 'runs', 'config')
      and exists (
        select 1 from pg_attribute a
        where a.attrelid = c.oid and a.attname = 'tenant_id' and not a.attisdropped
      )
  ) t
  where t.relrowsecurity = false
     or (
       -- deny-all, service_role-only tables: RLS on + 0 policies is the correct posture
       t.tablename not in ('router_credentials', 'tenant_keys', 'tenant_key_archive', 'siem_cursors',
                           'applied_calls')  -- O2 internal apply-marker, service_role-only (§D Phase 6: was analytics_applied_calls)
       and not exists (
         select 1 from pg_policies p
         where p.schemaname = t.schemaname and p.tablename = t.tablename
       )
     );

  if bad is not null then
    raise exception 'RLS coverage FAILED — tenant tables missing RLS/policy: %', bad;
  end if;
  raise notice 'RLS coverage OK';
end $$;

\echo '== 2. isolation negatives (cross-tenant / confidential / secrets / append-only audit) =='
begin;
  -- setup (superuser)
  insert into core.tenants(id, name, slug, is_platform, status, modified_by)
    values ('99999999-9999-9999-9999-999999999999', 'TestB', 'testb', false, 'active', 'test')
    on conflict (id) do nothing;
  -- §D LN-3a: sessions retired; the documents/inference_calls/execution_traces cross-tenant checks below carry the isolation assertion.
  insert into public.spaces(tenant_id, id, name, classification, owner_id, modified_by)
    values ('00000000-0000-0000-0000-000000000000', '5face999-0000-0000-0000-000000000099', 'S', 'confidential', 'aaaaaaaa-0000-0000-0000-000000000001', 't');
  insert into public.documents(tenant_id, id, original_filename, content_type, space_id, classification)
    values ('00000000-0000-0000-0000-000000000000', 'd0c99999-0000-0000-0000-000000000099', 'x.pdf', 'application/pdf', '5face999-0000-0000-0000-000000000099', 'confidential');

  -- inference ledger rows owned by tenant B — the platform (tenant A) user below
  -- must NOT see them (cross-tenant isolation).
  insert into metering.inference_calls(
      tenant_id, id, capability, adapter, model,
      cost_actual, duration_ms, status, fallback_sequence, recorded_at
  ) values (
      '99999999-9999-9999-9999-999999999999',
      'ca110000-0000-0000-0000-000000000001',
      'text_chat', 'anthropic', 'claude-sonnet',
      0.003, 1200, 'success', 0, now()
  );

  insert into metering.execution_traces(
      tenant_id, id, inference_call_id, trace, recorded_at
  ) values (
      '99999999-9999-9999-9999-999999999999',
      'd7ace000-0000-0000-0000-000000000001',
      'ca110000-0000-0000-0000-000000000001',
      '{"request_id":"test","status":"success","duration_ms":1200}',
      now()
  );

  set local role authenticated;
  -- outsider in the platform tenant (not a member of space S)
  set local request.jwt.claims = '{"sub":"cccccccc-cccc-cccc-cccc-cccccccccccc","tenant_id":"00000000-0000-0000-0000-000000000000"}';

  do $$
  begin
    if (select count(*) from public.documents where classification = 'confidential') <> 0 then
      raise exception 'FAIL confidential: non-member can see confidential documents';
    end if;

    begin
      perform 1 from keyvault.router_credentials;
      raise exception 'FAIL secrets: router_credentials readable by authenticated';
    exception when insufficient_privilege then null;
    end;

    begin
      update audit.audit_events set action = 'x';
      raise exception 'FAIL audit: UPDATE allowed for authenticated';
    exception when insufficient_privilege then null;
    end;

    -- inference_calls: the platform user cannot see the OTHER tenant's calls.
    -- Assert on the foreign tenant's rows specifically — the platform tenant may
    -- legitimately hold its own inference_calls, so a bare count(*)=0 is non-hermetic
    -- (it only passed on an empty table). RLS must hide the 99999999… rows.
    if exists (select 1 from metering.inference_calls
                where tenant_id = '99999999-9999-9999-9999-999999999999') then
      raise exception 'FAIL cross-tenant: platform user can see another tenant''s inference_calls';
    end if;

    -- execution_traces: same invariant — cannot see the other tenant's traces.
    if exists (select 1 from metering.execution_traces
                where tenant_id = '99999999-9999-9999-9999-999999999999') then
      raise exception 'FAIL cross-tenant: platform user can see another tenant''s execution_traces';
    end if;

    raise notice 'isolation negatives OK';
  end $$;
rollback;

\echo '== 3. owner-rights views: none selectable by anon/authenticated =='
-- A view WITHOUT security_invoker runs with its owner's rights, so the base tables' RLS does not
-- apply to the caller; a materialized view never applies it. Either one granted to anon or
-- authenticated returns every tenant's rows. Those views are gateway-internal (service_role) — the
-- API roles must read the RLS-covered base tables instead, or the view must be security_invoker.
do $$
declare
  bad text;
begin
  select string_agg(format('%I.%I (%s)', n.nspname, c.relname,
                           concat_ws('+',
                             case when has_table_privilege('anon', c.oid, 'select') then 'anon' end,
                             case when has_table_privilege('authenticated', c.oid, 'select') then 'authenticated' end)),
                    ', ' order by n.nspname, c.relname)
    into bad
  from pg_class c
  join pg_namespace n on n.oid = c.relnamespace
  where c.relkind in ('v', 'm')
    -- every schema except Postgres' own and the Supabase-managed ones, so a new app schema is covered
    and n.nspname not in ('pg_catalog', 'information_schema', 'pg_toast', 'extensions', 'auth', 'storage',
                          'realtime', '_realtime', 'vault', 'graphql', 'graphql_public', 'net', 'pgsodium',
                          'pgsodium_masks', 'supabase_functions', 'supabase_migrations', 'cron', 'pgbouncer',
                          '_analytics')
    and n.nspname not like 'pg\_%'
    and not (c.relkind = 'v' and coalesce(c.reloptions, '{}') @> array['security_invoker=true'])
    and (has_table_privilege('anon', c.oid, 'select')
         or has_table_privilege('authenticated', c.oid, 'select'));

  if bad is not null then
    raise exception 'view privileges FAILED: %', bad;
  end if;
  raise notice 'owner-rights view privileges OK';
end $$;

\echo '== 4. effective_chain_models: tenant-scoped for API roles =='
begin;
  insert into core.tenants(id, name, slug, is_platform, status, modified_by)
    values ('99999999-9999-9999-9999-999999999999', 'TestB', 'testb', false, 'active', 'test')
    on conflict (id) do nothing;
  insert into catalog.chains(tenant_id, id, name, capability_id, modified_by)
    select '99999999-9999-9999-9999-999999999999', 'c4a10000-0000-0000-0000-000000000099',
           'tenant-b-only', ct.id, 'test'
    from catalog.capability_types ct order by ct.id limit 1;
  insert into catalog.chain_models(tenant_id, fallback_chain_id, router_id, model_id, sequence_order, modified_by)
    select '99999999-9999-9999-9999-999999999999', 'c4a10000-0000-0000-0000-000000000099',
           me.router_id, me.model_id, 1, 'test'
    from catalog.model_endpoints me order by me.router_id, me.model_id limit 1;

  -- authenticated user of the platform tenant (tenant A): must never see tenant B's chain.
  set local role authenticated;
  set local request.jwt.claims = '{"sub":"cccccccc-cccc-cccc-cccc-cccccccccccc","tenant_id":"00000000-0000-0000-0000-000000000000"}';
  do $$
  begin
    begin
      if exists (select 1 from public.effective_chain_models
                  where tenant_id = '99999999-9999-9999-9999-999999999999') then
        raise exception 'FAIL effective_chain_models: tenant scoping (authenticated)';
      end if;
    exception when insufficient_privilege then null;
    end;
  end $$;

  set local role anon;
  set local request.jwt.claims = '{}';
  do $$
  begin
    begin
      if exists (select 1 from public.effective_chain_models) then
        raise exception 'FAIL effective_chain_models: tenant scoping (anon)';
      end if;
    exception when insufficient_privilege then null;
    end;
    raise notice 'effective_chain_models tenant scoping OK';
  end $$;
rollback;

\echo 'ALL RLS TESTS PASSED'

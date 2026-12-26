-- RLS · tenant isolation (RW1: gateway-mediated writes)
-- Every tenant-scoped table is readable only within the caller's tenant (JWT
-- tenant_id claim). PRIVILEGED tables are SELECT-only for `authenticated` — their
-- writes happen as service_role through the central gateway (the capability check
-- lives in C1 + the SELECT-only grant). Belt-and-suspenders: the RLS policy is
-- also SELECT-only, so even a mis-granted write is denied by RLS. service_role
-- bypasses RLS. documents + gateway-produced doc derivatives → knowledge.sql.
-- Idempotent (drop+create).

-- (1) Privileged tables — SELECT-only policy for authenticated.
do $$
declare r record;
begin
  for r in select * from (values
    ('core',   'memberships'),
    ('core',   'org_units'),      -- §D Phase 5: the ONE org tree (structure); tenant SELECT-only
    ('core',   'unit_levels'),    -- §D Phase 5: per-tenant tier labels
    ('core',   'unit_members'),   -- §D Phase 5: people→units (personal units seeded)
    ('core',   'roles'),
    ('core',   'role_permissions'),
    ('core',   'profile_roles'),
    ('core',   'tenant_languages'),
    ('catalog', 'chains'),
    ('catalog', 'chain_models'),
    -- G2: tiers are routing config in the same class as chains — a tenant reads its own
    -- (plus the platform defaults it inherits) and writes go through the gateway as
    -- service_role. Curated membership is as privileged as the chain it feeds.
    ('catalog', 'tiers'),
    ('catalog', 'tier_models'),
    -- Phase 4: the ranking quality margin is routing config in the same class as
    -- chains. The `tenant_id is null` platform default is service_role-only (the
    -- predicate never matches NULL), which is where the resolver reads it.
    ('catalog', 'ranking_policies'),
    ('public', 'spaces'),
    ('public', 'space_members'),
    ('governance', 'nodes'),  -- §D Phase 5: was public.budget_nodes (budget cap facet)
    ('governance', 'settings'),
    ('governance', 'platform_allowances'),  -- §12 (c): operator-set; the tenant reads its own
    -- devices: NOT tenant-wide — it has a bespoke own-vs-`device.manage` SELECT policy
    -- (devices_access in governance.sql). A generic `devices_read` here would OR with it
    -- and leak every in-tenant device to a plain member (O3-4).
    ('metering', 'inference_calls'),   -- §D Phase 6: moved public→metering
    ('metering', 'execution_traces'),
    ('metering', 'routing_attempts')   -- §D Ledger Normalize: normalized trace (service_role-write via trigger)
  ) as x(sch, tbl)
  loop
    execute format('alter table %I.%I enable row level security', r.sch, r.tbl);
    execute format('drop policy if exists %I on %I.%I', r.tbl || '_tenant', r.sch, r.tbl);
    execute format('drop policy if exists %I on %I.%I', r.tbl || '_read', r.sch, r.tbl);
    execute format(
      'create policy %I on %I.%I for select to authenticated '
      || 'using (tenant_id = (auth.jwt() ->> %L)::uuid)',
      r.tbl || '_read', r.sch, r.tbl, 'tenant_id'
    );
  end loop;
end $$;

-- (2) Benign tenant-scoped tables — full DML within the caller's tenant (member's
-- own session/collection data; not privileged like roles/budgets/chains).
do $$
declare r record;
begin
  for r in select * from (values
    ('public', 'document_collections'),  -- §D Ledger Normalize LN-3a: sessions/session_logs retired
    ('device', 'enroll_nonces'),  -- #70: enrollment challenges, tenant-scoped like devices
    ('core',   'member_invites')  -- #69: pending invites, tenant-scoped
  ) as x(sch, tbl)
  loop
    execute format('alter table %I.%I enable row level security', r.sch, r.tbl);
    execute format('drop policy if exists %I on %I.%I', r.tbl || '_tenant', r.sch, r.tbl);
    execute format(
      'create policy %I on %I.%I for all to authenticated '
      || 'using (tenant_id = (auth.jwt() ->> %L)::uuid) '
      || 'with check (tenant_id = (auth.jwt() ->> %L)::uuid)',
      r.tbl || '_tenant', r.sch, r.tbl, 'tenant_id', 'tenant_id'
    );
  end loop;
end $$;

-- (3) core.profiles — a user reads/updates only their OWN row (display prefs);
-- claims_version is bumped by the gateway (service_role), never self-raised.
alter table core.profiles enable row level security;
drop policy if exists profiles_self on core.profiles;
create policy profiles_self on core.profiles for select to authenticated
  using (id = auth.uid());

-- (4) core.permissions — global reference catalog, readable by all authenticated.
alter table core.permissions enable row level security;
drop policy if exists permissions_read on core.permissions;
create policy permissions_read on core.permissions for select to authenticated
  using (true);

-- (5) metering.feedback (§D Ledger Normalize §7-#4) — user-written explicit signals. OWNER-INSERT
-- (actor_id = auth.uid(), in-tenant) so the interaction loop can write, + tenant SELECT. No U/D
-- (immutable interaction record; a correction is a new row). service_role bypasses for rollups.
alter table metering.feedback enable row level security;
drop policy if exists feedback_owner_insert on metering.feedback;
create policy feedback_owner_insert on metering.feedback for insert to authenticated
  with check (tenant_id = (auth.jwt() ->> 'tenant_id')::uuid and actor_id = auth.uid());
drop policy if exists feedback_read on metering.feedback;
create policy feedback_read on metering.feedback for select to authenticated
  using (tenant_id = (auth.jwt() ->> 'tenant_id')::uuid);

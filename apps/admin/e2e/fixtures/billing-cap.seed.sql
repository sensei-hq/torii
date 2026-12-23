-- apps/admin/e2e/fixtures/billing-cap.seed.sql
--
-- A two-level branch for the billing cap-edit spec: a department under the tenant's org root and
-- a team under that department, each with a non-default period, enforcement, alert threshold and
-- floor, so the spec can prove a cap edit on /billing leaves every one of them as it was.
--
-- The tenant is resolved from the signing-in owner (the `email` psql variable), never a
-- hard-coded uuid. The two units carry fixed ids (e0000001…, e0000002…) that no real unit (a
-- random uuid) can collide with, and billing-cap.teardown.sql removes exactly those.
\set ON_ERROR_STOP on

\ir billing-cap.teardown.sql

create temporary table _ctx as
select m.tenant_id as tenant,
       (select ou.id
          from core.org_units ou
         where ou.tenant_id = m.tenant_id and ou.parent_id is null
         order by ou.level, ou.id
         limit 1) as root
  from core.memberships m
  join auth.users u on u.id = m.profile_id
 where u.email = :'email' and m.active
 order by m.assigned_at
 limit 1;

-- Without a resolved tenant + root every insert below would write zero rows (or fail on a NULL
-- tenant) and the spec would fail later with a misleading message, so stop here instead.
select (count(*) = 1 and bool_and(root is not null)) as resolved from _ctx \gset
\if :resolved
\else
  \echo 'billing-cap.seed.sql: no active membership with an org root for' :'email'
  \quit 3
\endif

insert into core.org_units (tenant_id, id, parent_id, level, name, modified_by)
select tenant, 'e0000001-0000-4000-8000-000000000001', root, 1, 'E2E Cap Dept', 'e2e'
  from _ctx;
insert into core.org_units (tenant_id, id, parent_id, level, name, modified_by)
select tenant, 'e0000002-0000-4000-8000-000000000002', 'e0000001-0000-4000-8000-000000000001',
       2, 'E2E Cap Team', 'e2e'
  from _ctx;

insert into governance.nodes
  (tenant_id, id, org_unit_id, cap_amount, period, enforcement, alert_threshold,
   free_floor_enabled, modified_by)
select tenant, 'e0000001-0000-4000-8000-000000000001', 'e0000001-0000-4000-8000-000000000001',
       500, 'monthly', 'hard', 0.9, true, 'e2e'
  from _ctx;
insert into governance.nodes
  (tenant_id, id, org_unit_id, cap_amount, period, enforcement, alert_threshold,
   free_floor_enabled, modified_by)
select tenant, 'e0000002-0000-4000-8000-000000000002', 'e0000002-0000-4000-8000-000000000002',
       100, 'weekly', 'soft', 0.8, false, 'e2e'
  from _ctx;

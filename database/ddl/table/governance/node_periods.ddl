-- database/ddl/table/governance/node_periods.ddl
set search_path to governance, core, extensions;

-- C3 period rollover: one row per CLOSED budget period of a node. When a daily/weekly/monthly
-- node's period ends, governance.roll_budget_periods copies the period's spend here, zeroes
-- governance.nodes.spent_amount and advances period_started_at — so the cap applies per period and
-- the previous period's spend stays readable. Written only by that function (service_role); one row
-- per node per window (the primary key).
create table if not exists node_periods (
  tenant_id          uuid not null
    references core.tenants(id) on delete cascade
, node_id            uuid not null
, period             governance.budget_period not null
, period_started_at  timestamptz   not null   -- the closed period's window: [started, ended)
, period_ended_at    timestamptz   not null
, cap_amount         numeric(14,6)            -- the cap in force when the period closed
, spent_amount       numeric(14,6) not null   -- what was spent in the period
, closed_at          timestamptz   not null default now()
, primary key (tenant_id, node_id, period_started_at)
, foreign key (tenant_id, node_id)
    references governance.nodes(tenant_id, id) on delete cascade
, check (period_ended_at > period_started_at)
);

comment on table node_periods is
'C3 period rollover: the closed periods of each budget node (governance.nodes) with the spend
recorded in each. Written by governance.roll_budget_periods when a period ends (lazily on reserve
or commit, or by public.budget_roll_due); one row per node per closed period (PK). Service_role-write,
tenant SELECT-only.';

-- database/ddl/table/governance/platform_allowances.ddl
set search_path to governance, core, extensions;

-- DECISIONS §12 (c): what a tenant may spend on the OPERATOR's provider keys (the env keys the
-- operator allows through TORII_OPERATOR_KEY_ROUTERS). Separate from governance.nodes, which is the
-- tenant's own budget and editable by its owner: this amount is set by the operator only (gateway
-- RPC, audited). Seeded by /rpc/orgs/create with the operator's trial amount (default 0). No row
-- reads as a $0 allowance.
create table if not exists platform_allowances (
  tenant_id       uuid not null
    references core.tenants(id) on delete cascade
, amount          numeric(14,6) not null default 0  -- micro-dollar precision, like governance.nodes
    check (amount >= 0)
, spent_amount    numeric(14,6) not null default 0  -- committed operator-key spend
, reserved_amount numeric(14,6) not null default 0  -- in-flight holds
, created_at      timestamptz   not null default now()
, modified_at     timestamptz   not null default now()
, modified_by     varchar not null
, primary key (tenant_id)
);

comment on table platform_allowances is
'Per-tenant allowance for spend served on the operator''s provider keys (DECISIONS §12 (c)). A call
may use an operator key only while amount - spent_amount - reserved_amount covers its worst-case
estimate; the gateway reserves that estimate in one conditional UPDATE and settles it with the spend
the operator key actually served. Operator-set only (gateway RPC, audited); no row = $0.
Service_role-write, tenant SELECT-only.';

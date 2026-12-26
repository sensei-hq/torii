set search_path to public, core, governance, extensions;

-- C3 period rollover sweep: roll over every node whose period has ended — for one tenant, or all of
-- them when p_tenant is null. Reserve and commit already roll a node over lazily before they touch it,
-- so caps never depend on this running; the sweep keeps idle nodes (and the budget tree) current.
-- SKIP LOCKED: a node a reserve/commit holds right now is left to that transaction (it rolls the node
-- over itself), so the sweep never waits on, or deadlocks with, the hot path. Returns how many nodes
-- were rolled over; running it again at once returns 0.
create or replace function public.budget_roll_due(
  p_tenant uuid default null
) returns integer
language plpgsql
as $$
declare
  r   record;
  v_n integer := 0;
begin
  for r in
    select n.tenant_id, n.id
      from governance.nodes n
     where (p_tenant is null or n.tenant_id = p_tenant)
       and now() >= n.period_started_at + governance.budget_period_length(n.period)
     order by n.tenant_id, n.id
       for update skip locked
  loop
    v_n := v_n + governance.roll_budget_periods(r.tenant_id, array[r.id]);
  end loop;
  return v_n;
end;
$$;

revoke execute on function public.budget_roll_due(uuid) from public;
grant execute on function public.budget_roll_due(uuid) to service_role;

comment on function public.budget_roll_due is
'C3: sweep — roll over every node (of p_tenant, or all tenants) whose budget period has ended. Skips
nodes another transaction holds; idempotent. service_role only.';

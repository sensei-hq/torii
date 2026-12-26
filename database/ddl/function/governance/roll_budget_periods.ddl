set search_path to governance, core, audit, extensions;

-- C3 period rollover: start a new period on every node in p_ids whose period has ended
-- (now() >= period_started_at + its length). For each such node, in one transaction with the caller:
--   1. archive the closed period [period_started_at, period_started_at + length) and its spend in
--      governance.node_periods,
--   2. zero spent_amount and advance period_started_at to the start of the CURRENT period (whole
--      periods from the old start, so idle periods are skipped and the window never drifts),
--   3. write one `budget.period_reset` audit row.
-- reserved_amount is untouched: holds in flight stay held and settle into the period they commit in.
--
-- Concurrency: the due rows are locked FOR UPDATE (in id order) and the due test is part of the
-- locking query, so a racer that waited on the lock re-checks the row it finally gets — it sees the
-- advanced period_started_at and does nothing. The spend that is archived is the locked row's, so a
-- commit can never land between the read and the reset. Rows the caller already holds (reserve and
-- commit lock the path first) are simply re-read. Returns how many nodes were rolled over.
create or replace function governance.roll_budget_periods(
  p_tenant uuid,
  p_ids    uuid[]
) returns integer
language plpgsql
as $$
declare
  r       record;
  v_len   interval;
  v_k     integer;
  v_start timestamptz;
  v_n     integer := 0;
begin
  for r in
    select n.id, n.period, n.cap_amount, n.spent_amount, n.period_started_at
      from governance.nodes n
     where n.tenant_id = p_tenant and n.id = any(p_ids)
       and now() >= n.period_started_at + governance.budget_period_length(n.period)
     order by n.id
       for update
  loop
    v_len := governance.budget_period_length(r.period);

    -- k = the number of whole periods between the old start and now (k >= 1 because it is due).
    -- Estimate from seconds, then correct, since months differ in length.
    v_k := greatest(1, floor(extract(epoch from now() - r.period_started_at)
                             / extract(epoch from v_len))::integer);
    while v_k > 1 and r.period_started_at + v_k * v_len > now() loop
      v_k := v_k - 1;
    end loop;
    while r.period_started_at + (v_k + 1) * v_len <= now() loop
      v_k := v_k + 1;
    end loop;
    v_start := r.period_started_at + v_k * v_len;

    insert into governance.node_periods
      (tenant_id, node_id, period, period_started_at, period_ended_at, cap_amount, spent_amount)
    values
      (p_tenant, r.id, r.period, r.period_started_at, r.period_started_at + v_len,
       r.cap_amount, r.spent_amount)
    -- the same window archived again only happens if period_started_at was moved back by hand;
    -- add to it rather than refuse the reserve, so no spend is dropped.
    on conflict (tenant_id, node_id, period_started_at) do update
       set spent_amount    = governance.node_periods.spent_amount + excluded.spent_amount,
           period_ended_at = excluded.period_ended_at,
           cap_amount      = excluded.cap_amount,
           closed_at       = excluded.closed_at;

    update governance.nodes
       set spent_amount = 0,
           period_started_at = v_start
     where tenant_id = p_tenant and id = r.id;

    insert into audit.audit_events (tenant_id, action, target_type, target_id, data)
    values (p_tenant, 'budget.period_reset', 'budget_node', r.id,
            jsonb_build_object(
              'period',                     r.period,
              'previous_period_started_at', r.period_started_at,
              'previous_period_ended_at',   r.period_started_at + v_len,
              'cap_amount',                 r.cap_amount,
              'spent_amount',               r.spent_amount,
              'period_started_at',          v_start));

    v_n := v_n + 1;
  end loop;
  return v_n;
end;
$$;

revoke execute on function governance.roll_budget_periods(uuid, uuid[]) from public;
grant execute on function governance.roll_budget_periods(uuid, uuid[]) to service_role;

comment on function governance.roll_budget_periods is
'C3: start a new period on each node in p_ids whose period has ended — archive the closed period''s
spend (governance.node_periods), zero spent_amount, advance period_started_at, audit
budget.period_reset. Locks the due rows; idempotent and race-safe. Called by budget_reserve,
budget_commit, run admission/settle and the budget_roll_due sweep. service_role only.';

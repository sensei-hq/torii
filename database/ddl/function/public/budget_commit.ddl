set search_path to public, core, governance, extensions;

-- C3/RW7: commit a hold — release its reserve on the path and add the ACTUAL
-- metered cost to spent_amount. Idempotent (acts once: on an active hold, or on one that lapsed and was
-- expired first — its reserve is already freed, so only the spend is recorded).
-- §D Phase 5: the path rows are governance.nodes (path_node_ids unchanged — node ids == unit ids).
create or replace function public.budget_commit(
  p_tenant uuid,
  p_hold   uuid,
  p_actual numeric
) returns void
language plpgsql
as $$
declare
  v_path   uuid[];
  v_amount numeric;
  v_status governance.hold_status;
begin
  -- An expired hold is still committed: the call finished after its hold lapsed, and what it spent
  -- counts. Waiting on a concurrent expiry re-reads the row, so the reserve is freed exactly once.
  select path_node_ids, amount, status into v_path, v_amount, v_status
    from public.budget_holds
   where tenant_id = p_tenant and id = p_hold and status in ('active', 'expired')
   for update;
  if not found then return; end if;

  -- Lock the whole path in id order — the order budget_reserve and run admission/settle take it —
  -- before anything else touches a node, so a commit and a reserve on one path queue rather than
  -- deadlock (rolling over the due nodes first would lock them out of order).
  perform 1 from governance.nodes
   where tenant_id = p_tenant and id = any(v_path)
   order by id
   for update;

  -- A node whose period has ended starts a new one first, so the spend lands in the period it is
  -- committed in and a closed period's archived spend is final.
  perform governance.roll_budget_periods(p_tenant, v_path);

  update governance.nodes
     set reserved_amount = case when v_status = 'active'
                                then greatest(0, reserved_amount - v_amount)
                                else reserved_amount end,
         spent_amount    = spent_amount + p_actual
   where tenant_id = p_tenant and id = any(v_path);

  update public.budget_holds set status = 'committed'
   where tenant_id = p_tenant and id = p_hold;
end;
$$;

revoke execute on function public.budget_commit(uuid, uuid, numeric) from public;
grant execute on function public.budget_commit(uuid, uuid, numeric) to service_role;

comment on function public.budget_commit is
'C3/RW7: release a hold and record actual spend on the node path. service_role only.';

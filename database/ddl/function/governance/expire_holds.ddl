set search_path to governance, public, extensions;

-- C3 hold expiry: a hold that was never committed or released (the call was abandoned, the process
-- stopped) lapses at its expires_at. This frees the lapsed active holds of one tenant — all of them,
-- or, when p_path is given, those whose path shares a node with it — marking each 'expired' and
-- taking its amount off reserved_amount on every node of its path.
--
-- Locks: the path nodes of every hold it frees, plus p_path, are locked FOR UPDATE in one statement,
-- in id order (the order reserve, commit and run admission take), and only then are the hold rows
-- locked, with SKIP LOCKED. A hold a commit or release holds right now is left to it, so it is never
-- waited on and never freed twice; a hold row is re-checked once locked, so one settled meanwhile is
-- left alone. Callers that pass p_path (budget_reserve) hold that path locked when this returns.
-- Returns how many holds were expired.
create or replace function governance.expire_holds(
  p_tenant uuid,
  p_path   uuid[] default null
) returns integer
language plpgsql
as $$
declare
  r       record;
  v_holds uuid[];
  v_lock  uuid[];
  v_n     integer := 0;
begin
  select coalesce(array_agg(h.id), '{}')
    into v_holds
    from public.budget_holds h
   where h.tenant_id = p_tenant
     and h.status = 'active'
     and h.expires_at <= now()
     and (p_path is null or h.path_node_ids && p_path);

  select coalesce(array_agg(distinct x), '{}')
    into v_lock
    from (select unnest(coalesce(p_path, '{}')) as x
          union
          select unnest(h.path_node_ids)
            from public.budget_holds h
           where h.tenant_id = p_tenant and h.id = any(v_holds)) s;

  perform 1 from governance.nodes
   where tenant_id = p_tenant and id = any(v_lock)
   order by id
   for update;

  for r in
    select h.id, h.path_node_ids, h.amount
      from public.budget_holds h
     where h.tenant_id = p_tenant and h.id = any(v_holds)
       and h.status = 'active' and h.expires_at <= now()
     order by h.id
       for update skip locked
  loop
    update governance.nodes
       set reserved_amount = greatest(0, reserved_amount - r.amount)
     where tenant_id = p_tenant and id = any(r.path_node_ids);

    update public.budget_holds set status = 'expired'
     where tenant_id = p_tenant and id = r.id;

    v_n := v_n + 1;
  end loop;

  return v_n;
end;
$$;

revoke execute on function governance.expire_holds(uuid, uuid[]) from public;
grant execute on function governance.expire_holds(uuid, uuid[]) to service_role;

comment on function governance.expire_holds is
'C3: expire the lapsed active holds of a tenant (or those on p_path), freeing their reserve on every
path node. Locks the path nodes in id order before the holds (SKIP LOCKED), so a hold being settled
is never freed twice. Internal — called by budget_reserve and budget_expire_holds.';

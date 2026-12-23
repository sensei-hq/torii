set search_path to public, core, governance, extensions;

-- C3 hold expiry sweep: expire every lapsed hold — for one tenant, or all of them when p_tenant is
-- null — freeing its reserve on its path (governance.expire_holds). budget_reserve already frees the
-- lapsed holds on its own path before it checks headroom, so caps never depend on this running; the
-- sweep keeps idle paths, and the budget tree, from showing headroom held by abandoned calls.
-- Tenants are taken in id order, so concurrent sweeps take node locks in one global order. Returns
-- how many holds were expired; running it again at once returns 0.
create or replace function public.budget_expire_holds(
  p_tenant uuid default null
) returns integer
language plpgsql
as $$
declare
  r   record;
  v_n integer := 0;
begin
  for r in
    select distinct h.tenant_id
      from public.budget_holds h
     where h.status = 'active' and h.expires_at <= now()
       and (p_tenant is null or h.tenant_id = p_tenant)
     order by h.tenant_id
  loop
    v_n := v_n + governance.expire_holds(r.tenant_id);
  end loop;
  return v_n;
end;
$$;

revoke execute on function public.budget_expire_holds(uuid) from public;
grant execute on function public.budget_expire_holds(uuid) to service_role;

comment on function public.budget_expire_holds is
'C3: sweep — expire every lapsed budget hold (of p_tenant, or all tenants) and free its reserve.
Never waits on, or frees twice, a hold being committed or released; idempotent. service_role only.';

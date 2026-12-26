set search_path to public, core, governance, extensions;

-- C3 hold renewal: a call that is still running keeps its hold from lapsing by moving its expiry to
-- now + p_ttl_secs. The gateway renews every live hold on a timer until it is committed or released,
-- so a long call (slow model, fallback chain, retried commit) keeps its reserve, while a hold whose
-- holder stopped still lapses one ttl after its last renewal. Only an 'active' hold is renewed: one
-- already committed, released or expired is left as it is (an expired hold's reserve is gone and is
-- not taken back here). Touches the hold row only — no node locks, so it never orders against
-- reserve/commit/expiry. Returns whether the hold was renewed.
create or replace function public.budget_extend_hold(
  p_tenant   uuid,
  p_hold     uuid,
  p_ttl_secs integer
) returns boolean
language plpgsql
as $$
begin
  if p_ttl_secs is null or p_ttl_secs <= 0 then
    raise exception 'hold ttl must be positive (got %)', p_ttl_secs using errcode = 'invalid_parameter_value';
  end if;

  update public.budget_holds
     set expires_at = now() + make_interval(secs => p_ttl_secs)
   where tenant_id = p_tenant and id = p_hold and status = 'active';
  return found;
end;
$$;

revoke execute on function public.budget_extend_hold(uuid, uuid, integer) from public;
grant execute on function public.budget_extend_hold(uuid, uuid, integer) to service_role;

comment on function public.budget_extend_hold is
'C3: renew a live (active) budget hold — expires_at = now() + ttl. Settled or expired holds are left
alone; returns whether the hold was renewed. service_role only.';

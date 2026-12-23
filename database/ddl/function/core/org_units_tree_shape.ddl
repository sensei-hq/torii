set search_path to core, extensions;

-- C3: the org tree's shape decides which caps a call is reserved against (budget_reserve walks
-- parent_id leaf → root), so it is enforced here, for every writer, not only in the upsert RPC.
-- Together with uq_org_units_one_root (one parent_id IS NULL row per tenant) this keeps each tenant's
-- org_units a single rooted tree:
--   * the root stays the root — it cannot be re-parented;
--   * a non-root node cannot become a root;
--   * a node cannot be its own parent, nor move under one of its own descendants (no cycles).
-- A parent in another tenant is already impossible: the self-FK is composite (tenant_id, parent_id).
-- Re-parenting takes a per-tenant transaction lock so two concurrent moves cannot each pass the
-- ancestor check against the old tree and together close a cycle. Refusals raise check_violation
-- with constraint 'org_units_tree_shape', which the gateway maps to a 400.
create or replace function core.org_units_tree_shape() returns trigger
language plpgsql as $$
begin
  if TG_OP = 'UPDATE' then
    if NEW.parent_id is not distinct from OLD.parent_id then
      return NEW;
    end if;
    if OLD.parent_id is null then
      raise exception using errcode = 'check_violation', constraint = 'org_units_tree_shape',
        message = 'the org root cannot be moved';
    end if;
    if NEW.parent_id is null then
      raise exception using errcode = 'check_violation', constraint = 'org_units_tree_shape',
        message = 'only the org root may have no parent';
    end if;
  end if;

  if NEW.parent_id is null then
    return NEW;  -- a new root; uq_org_units_one_root admits only the tenant's first
  end if;

  if NEW.parent_id = NEW.id then
    raise exception using errcode = 'check_violation', constraint = 'org_units_tree_shape',
      message = 'a node cannot be its own parent';
  end if;

  if TG_OP = 'UPDATE' then
    perform pg_advisory_xact_lock(hashtextextended('core.org_units.tree:' || NEW.tenant_id::text, 0));
    -- `union` (not `union all`) stops the walk even if the stored tree were already cyclic.
    if exists (
      with recursive up as (
        select ou.id, ou.parent_id from core.org_units ou
         where ou.tenant_id = NEW.tenant_id and ou.id = NEW.parent_id
        union
        select ou.id, ou.parent_id from core.org_units ou
          join up on ou.id = up.parent_id
         where ou.tenant_id = NEW.tenant_id
      )
      select 1 from up where up.id = NEW.id
    ) then
      raise exception using errcode = 'check_violation', constraint = 'org_units_tree_shape',
        message = 'a node cannot move under its own descendant';
    end if;
  end if;

  return NEW;
end $$;

create or replace trigger org_units_tree_shape
  before insert or update of parent_id on core.org_units
  for each row execute function core.org_units_tree_shape();

comment on function core.org_units_tree_shape is
'C3: keeps each tenant''s org_units one rooted tree — the root cannot be re-parented, a non-root
cannot become a root, no self/descendant parent (no cycles). With uq_org_units_one_root. Raises
check_violation (constraint org_units_tree_shape).';

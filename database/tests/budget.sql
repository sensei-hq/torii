-- C3/RW7 · hard budget reserve test — proves a hard cap cannot be exceeded.
\set ON_ERROR_STOP on
\echo '== C3 hard-reserve: over-cap reserves are rejected =='
begin;
  -- §D Phase 5: structure in core.org_units, caps in governance.nodes (id == org_unit_id, DC-1).
  -- org (cap 100, hard) → user (no cap), hung under the tenant's seeded (uncapped) root: one root per
  -- tenant. Levels 1/3 must exist in unit_levels (seeded for the platform tenant).
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a1',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'Org',false,'t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2','b0d0e000-0000-0000-0000-0000000000a1',3,'U',true,'t');
  insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a1','b0d0e000-0000-0000-0000-0000000000a1',100,'hard','t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2','b0d0e000-0000-0000-0000-0000000000a2',null,'hard','t');

  do $$
  declare h1 uuid; h2 uuid;
  begin
    -- reserve 60 on the user → ok (org headroom 100)
    h1 := public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2',60);
    if (select reserved_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000a1') <> 60 then
      raise exception 'FAIL: org.reserved should be 60'; end if;

    -- a second 60 would exceed the org cap (100-60=40 < 60) → must raise
    begin
      h2 := public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2',60);
      raise exception 'FAIL: over-cap reserve was ALLOWED (hard cap breached)';
    exception when check_violation then null; end;

    -- commit h1 with actual 50 → org.spent=50, reserved=0
    perform public.budget_commit('00000000-0000-0000-0000-000000000000',h1,50);
    if (select spent_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000a1') <> 50
       or (select reserved_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000a1') <> 0 then
      raise exception 'FAIL: commit did not settle spent/reserved'; end if;

    -- now headroom is 50; a 60 reserve still exceeds → raise; a 40 is fine
    begin
      perform public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2',60);
      raise exception 'FAIL: 60 reserve allowed with only 50 headroom';
    exception when check_violation then null; end;
    perform public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000a2',40);

    raise notice 'C3 hard-reserve invariant holds ✓';
  end $$;
rollback;
\echo 'BUDGET RESERVE TEST PASSED'

\echo '== C3 precision: sub-cent spend accrues (numeric(14,6), not rounded to 0) =='
begin;
  -- Regression guard: per-call costs are sub-cent (~$0.0002). If budget_nodes
  -- amounts revert to numeric(12,2) these round to 0.00 and spend never accrues
  -- (a silent budget leak). org cap 1.00 → user (no cap).
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b1',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'OrgP',false,'t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b2','b0d0e000-0000-0000-0000-0000000000b1',3,'UP',true,'t');
  insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b1','b0d0e000-0000-0000-0000-0000000000b1',1,'hard','t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b2','b0d0e000-0000-0000-0000-0000000000b2',null,'hard','t');
  do $$
  declare h uuid;
  begin
    h := public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b2',0.001);
    perform public.budget_commit('00000000-0000-0000-0000-000000000000',h,0.000204);
    if (select spent_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000b1') <> 0.000204 then
      raise exception 'FAIL: sub-cent spend rounded away (spent=%); budget_nodes amounts must be numeric(14,6)',
        (select spent_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000b1'); end if;

    -- many sub-cent commits must accumulate, not vanish.
    for i in 1..10 loop
      h := public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000b2',0.001);
      perform public.budget_commit('00000000-0000-0000-0000-000000000000',h,0.0001);
    end loop;
    if (select spent_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000b1') <> 0.001204 then
      raise exception 'FAIL: sub-cent commits did not accumulate (spent=%)',
        (select spent_amount from governance.nodes where id='b0d0e000-0000-0000-0000-0000000000b1'); end if;

    raise notice 'C3 sub-cent accrual holds ✓';
  end $$;
rollback;
\echo 'BUDGET PRECISION TEST PASSED'

\echo '== C3 org-tree shape: one root per tenant, root fixed, no cycles =='
begin;
  -- The platform tenant already has its seeded org root (seed_rework.sql). Hang a dept and a team
  -- under it, then try every write that would change the tree's shape. Each must be refused by the
  -- database itself (index/trigger), so every writer — not only /rpc/budgets/upsert-node — is held
  -- to it, and the tree must be unchanged afterwards.
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by)
    select '00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000c1',id,1,'Dept',false,'t'
      from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null;
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000c2','b0d0e000-0000-0000-0000-0000000000c1',2,'Team',false,'t');
  -- a second tenant with its own root (the cross-tenant parent case).
  insert into core.tenants(id,name,slug,modified_by) values
    ('b0d0e000-0000-0000-0000-00000000c0de','Other','budget-tree-other','t');
  insert into core.unit_levels(tenant_id,level,label) values
    ('b0d0e000-0000-0000-0000-00000000c0de',0,'Organization');
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('b0d0e000-0000-0000-0000-00000000c0de','b0d0e000-0000-0000-0000-0000000000d1',null,0,'OtherOrg',false,'t');

  do $$
  declare
    t    constant uuid := '00000000-0000-0000-0000-000000000000';
    root constant uuid := (select id from core.org_units where tenant_id = '00000000-0000-0000-0000-000000000000' and parent_id is null);
    dept constant uuid := 'b0d0e000-0000-0000-0000-0000000000c1';
    team constant uuid := 'b0d0e000-0000-0000-0000-0000000000c2';
    before_tree text;
    after_tree  text;
    refused boolean;
  begin
    select string_agg(id::text || '>' || coalesce(parent_id::text, '-'), ',' order by id)
      into before_tree from core.org_units where tenant_id = t;

    -- 1. a second root in the same tenant
    begin
      insert into core.org_units(tenant_id,id,parent_id,level,name,modified_by)
        values (t,'b0d0e000-0000-0000-0000-0000000000c3',null,0,'Second root','t');
      raise exception 'FAIL: a tenant accepted a second org root';
    exception when unique_violation or check_violation then null; end;

    -- 2. a new node that is its own parent
    begin
      insert into core.org_units(tenant_id,id,parent_id,level,name,modified_by)
        values (t,'b0d0e000-0000-0000-0000-0000000000c4','b0d0e000-0000-0000-0000-0000000000c4',2,'Self','t');
      raise exception 'FAIL: a node was accepted as its own parent (insert)';
    exception when check_violation then null; end;

    -- 3. re-parent a node under itself
    begin
      update core.org_units set parent_id = dept where tenant_id = t and id = dept;
      raise exception 'FAIL: a node was re-parented under itself';
    exception when check_violation then null; end;

    -- 4. re-parent a node under its own descendant
    begin
      update core.org_units set parent_id = team where tenant_id = t and id = dept;
      raise exception 'FAIL: a node was re-parented under its own descendant';
    exception when check_violation then null; end;

    -- 5. re-parent the root (the same statement shape the upsert RPC sends)
    begin
      insert into core.org_units(tenant_id,id,parent_id,level,name,modified_by)
        values (t, root, team, 0, 'Organization', 't')
      on conflict (tenant_id, id) do update set parent_id = excluded.parent_id;
      raise exception 'FAIL: the org root was re-parented';
    exception when check_violation then null; end;

    -- 6. a non-root node turned into a root
    begin
      update core.org_units set parent_id = null where tenant_id = t and id = team;
      raise exception 'FAIL: a non-root node became a root';
    exception when unique_violation or check_violation then null; end;

    -- 7. a parent from another tenant
    begin
      insert into core.org_units(tenant_id,id,parent_id,level,name,modified_by)
        values (t,'b0d0e000-0000-0000-0000-0000000000c5','b0d0e000-0000-0000-0000-0000000000d1',2,'Foreign','t');
      raise exception 'FAIL: a node was accepted under another tenant''s parent';
    exception when foreign_key_violation then null; end;

    select string_agg(id::text || '>' || coalesce(parent_id::text, '-'), ',' order by id)
      into after_tree from core.org_units where tenant_id = t;
    if after_tree is distinct from before_tree then
      raise exception 'FAIL: refused writes changed the tree (% → %)', before_tree, after_tree;
    end if;

    -- Legitimate edits still work: rename the root in place, and move the team up to the root.
    update core.org_units set name = 'Renamed' where tenant_id = t and id = root;
    insert into core.org_units(tenant_id,id,parent_id,level,name,modified_by)
      values (t, root, null, 0, 'Organization', 't')
    on conflict (tenant_id, id) do update set parent_id = excluded.parent_id, name = excluded.name;
    update core.org_units set parent_id = root where tenant_id = t and id = team;
    if (select parent_id from core.org_units where tenant_id = t and id = team) <> root then
      raise exception 'FAIL: a valid move was not applied'; end if;

    raise notice 'C3 org-tree shape invariants hold ✓';
  end $$;
rollback;
\echo 'ORG TREE SHAPE TEST PASSED'

\echo '== C3 tree walks terminate on a cyclic org tree =='
begin;
  -- Force a cycle past every write guard (triggers and FKs off for this transaction only), then
  -- prove the ancestor walks still return promptly: budget_reserve refuses with an error, and the
  -- analytics walk terminates. Without a cycle guard both recurse until the statement times out.
  set local session_replication_role = replica;
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e1','b0d0e000-0000-0000-0000-0000000000e2',1,'CycA',false,'t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e2','b0d0e000-0000-0000-0000-0000000000e1',2,'CycB',false,'t');
  insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e1','b0d0e000-0000-0000-0000-0000000000e1',100,'hard','t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e2','b0d0e000-0000-0000-0000-0000000000e2',100,'hard','t');
  set local session_replication_role = origin;
  set local statement_timeout = '5s';

  do $$
  declare unit uuid;
  begin
    begin
      perform public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e2',1);
      raise exception 'FAIL: budget_reserve accepted a reserve on a cyclic path';
    exception
      when query_canceled then
        raise exception 'FAIL: budget_reserve did not terminate on a cyclic org tree';
      when others then
        if sqlerrm like 'FAIL:%' then raise; end if;
    end;

    begin
      unit := core.org_unit_ancestor_at_level('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000000e2',0);
    exception when query_canceled then
      raise exception 'FAIL: org_unit_ancestor_at_level did not terminate on a cyclic org tree';
    end;
    if unit is not null then
      raise exception 'FAIL: a cyclic path resolved to an org root (%)', unit; end if;

    raise notice 'C3 cyclic-tree walks terminate ✓';
  end $$;
rollback;
\echo 'ORG TREE CYCLE TEST PASSED'
